mod ai;
mod apply;
mod card;
mod config;
mod db;
mod eval;
mod features;
mod imap;
mod metrics;
mod owner;
mod router;
mod routes;
mod rules;
mod similar;
mod sync;
mod telemetry;
mod utf7;
mod watch;
mod web;

use std::path::PathBuf;
use std::process::ExitCode;

use anyhow::Result;
use clap::{Parser, Subcommand};

use crate::config::Config;
use crate::db::Db;
use crate::telemetry::Telemetry;

#[derive(Parser)]
#[command(
    version,
    about = "Files IMAP mail into folders by rules and learned patterns"
)]
struct Cli {
    /// Path to the TOML config.
    #[arg(long, default_value = "/etc/mail-organizer/config.toml")]
    config: PathBuf,
    #[command(subcommand)]
    command: Command,
}

#[derive(Subcommand)]
enum Command {
    /// Create or upgrade the database schema.
    Migrate,
    /// Run the watchers and the web UI.
    Serve,
    /// Time-ordered folder agreement using older training examples.
    Eval {
        #[arg(long)]
        account: Option<String>,
        #[arg(long, default_value_t = 2000)]
        limit: usize,
        /// Evaluate the routing tree alone (a few requests per message).
        #[arg(long)]
        ai: bool,
        /// Compare the routing tree's stored answers with where you put the
        /// mail, per confidence threshold; asks the model nothing.
        #[arg(long, conflicts_with = "ai")]
        verdicts: bool,
    },
    /// Export or import operator rules as JSON.
    Rules {
        #[command(subcommand)]
        command: RulesCommand,
    },
    /// Show or set the mode (shadow decides only; live also moves mail).
    Mode { mode: Option<String> },
    /// Export or import the routing trees (folder descriptions and questions) as JSON.
    Routes {
        #[command(subcommand)]
        command: RoutesCommand,
    },
    /// Ask the routing tree about filed mail, what you marked wrong first, and
    /// offer moves under Check filing.
    Suggest {
        #[arg(long)]
        account: Option<String>,
        #[arg(long, default_value_t = 2000)]
        limit: usize,
    },
}

#[derive(Subcommand)]
enum RoutesCommand {
    Export,
    /// Replace the trees of the accounts in the file (`-` for stdin).
    Import {
        file: String,
    },
}

#[derive(Subcommand)]
enum RulesCommand {
    Export,
    /// Replace all rules with the file's (`-` for stdin).
    Import {
        file: String,
        /// Change nothing; show how much mail each rule would file or move to
        /// Trash now.
        #[arg(long)]
        dry_run: bool,
    },
}

#[tokio::main]
async fn main() -> ExitCode {
    let cli = Cli::parse();
    let config = match Config::load(&cli.config) {
        Ok(config) => config,
        Err(e) => {
            telemetry::init_tracing(None);
            tracing::error!("{e:#}");
            return ExitCode::FAILURE;
        }
    };
    let telemetry = match &cli.command {
        Command::Serve => match Telemetry::start(&config.telemetry) {
            Ok(t) => t,
            Err(e) => {
                telemetry::init_tracing(None);
                tracing::error!("{e:#}");
                return ExitCode::FAILURE;
            }
        },
        _ => Telemetry::disabled(),
    };
    telemetry::init_tracing(telemetry.tracer());
    let result = run(cli.command, config).await;
    telemetry.shutdown();
    match result {
        Ok(()) => ExitCode::SUCCESS,
        Err(e) => {
            tracing::error!("{e:#}");
            ExitCode::FAILURE
        }
    }
}

async fn run(command: Command, config: Config) -> Result<()> {
    let db = Db::open(&config.db)?;
    if !matches!(command, Command::Migrate) {
        db.write(db::migrate).await?;
    }
    match command {
        Command::Migrate => {
            let n = db.write(db::migrate).await?;
            println!("applied {n} migration(s)");
        }
        Command::Mode { mode } => {
            let mode = match mode.as_deref() {
                None => None,
                Some("shadow") => Some(db::Mode::Shadow),
                Some("live") => Some(db::Mode::Live),
                Some(other) => anyhow::bail!("unknown mode {other:?}, want shadow or live"),
            };
            let current = db
                .write(move |c| {
                    if let Some(m) = mode {
                        db::set_mode(c, m)?;
                    }
                    db::mode(c)
                })
                .await?;
            println!("{}", current.as_str());
        }
        Command::Routes {
            command: RoutesCommand::Export,
        } => {
            let doc = db.read(routes::export).await?;
            println!("{}", serde_json::to_string_pretty(&doc)?);
        }
        Command::Routes {
            command: RoutesCommand::Import { file },
        } => {
            let text = if file == "-" {
                std::io::read_to_string(std::io::stdin())?
            } else {
                std::fs::read_to_string(&file)?
            };
            let doc: serde_json::Value = serde_json::from_str(&text)?;
            for (account, n) in db.write(move |c| routes::import(c, &doc)).await? {
                println!("{account}: {n} folder(s)");
            }
        }
        Command::Rules {
            command: RulesCommand::Export,
        } => {
            let doc = db.read(rules::export).await?;
            println!("{}", serde_json::to_string_pretty(&doc)?);
        }
        Command::Rules {
            command: RulesCommand::Import { file, dry_run },
        } => {
            let text = if file == "-" {
                std::io::read_to_string(std::io::stdin())?
            } else {
                std::fs::read_to_string(&file)?
            };
            let doc: serde_json::Value = serde_json::from_str(&text)?;
            if dry_run {
                let rules = rules::parse_ruleset(&doc)?;
                let accounts: Vec<String> = config.accounts.into_iter().map(|a| a.name).collect();
                for (rule, n) in db
                    .read(move |c| apply::preview(c, &accounts, rules))
                    .await?
                {
                    match rule.dest {
                        Some(dest) => println!("{}: {n} from the inbox to {dest}", rule.id),
                        None => println!("{}: {n} to Trash", rule.id),
                    }
                }
                return Ok(());
            }
            let n = db.write(move |c| rules::import(c, &doc)).await?;
            println!("imported {n} rule(s)");
        }
        Command::Serve => serve(db, config).await?,
        Command::Suggest { account, limit } => {
            let llm = config
                .llm
                .as_ref()
                .ok_or_else(|| anyhow::anyhow!("suggest needs [llm] in the config"))?;
            for account in config.select(account.as_deref())? {
                let (routed, added) = ai::suggest(&db, &account, limit, llm).await?;
                println!(
                    "{}: routed {routed}, {added} new suggestion(s)",
                    account.name
                );
            }
        }
        Command::Eval {
            account,
            limit,
            ai,
            verdicts,
        } => {
            for account in config.select(account.as_deref())? {
                if verdicts {
                    let name = account.name.clone();
                    let answers = db.read(move |c| eval::verdicts(c, &name)).await?;
                    eval::print_verdicts(&account.name, &answers);
                    continue;
                }
                if ai {
                    let llm = config
                        .llm
                        .as_ref()
                        .ok_or_else(|| anyhow::anyhow!("--ai needs [llm] in the config"))?;
                    let report = ai::evaluate(&db, &account, limit, llm).await?;
                    ai::print(&account.name, &report);
                    continue;
                }
                let name = account.name.clone();
                let report = db.read(move |c| eval::evaluate(c, &name, limit)).await?;
                eval::print(&account.name, &report);
            }
        }
    }
    Ok(())
}

async fn bind(addr: &str, name: &str) -> Result<tokio::net::TcpListener> {
    let listener = tokio::net::TcpListener::bind(addr)
        .await
        .map_err(|e| anyhow::anyhow!("binding the {name} listener {addr}: {e}"))?;
    tracing::info!("{name} listening on {addr}");
    Ok(listener)
}

async fn shutdown_signal() {
    let ctrl_c = tokio::signal::ctrl_c();
    #[cfg(unix)]
    {
        let mut term = tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate())
            .expect("SIGTERM handler");
        tokio::select! {
            _ = ctrl_c => {}
            _ = term.recv() => {}
        }
    }
    #[cfg(not(unix))]
    let _ = ctrl_c.await;
}

async fn serve(db: Db, config: Config) -> Result<()> {
    let handle = metrics::install()?;
    let metrics_listener = bind(&config.metrics_listen, "metrics").await?;
    let listener = bind(&config.listen, "web").await?;
    tokio::spawn(async move {
        if let Err(e) = axum::serve(metrics_listener, metrics::router(handle)).await {
            tracing::error!("metrics listener failed: {e}");
        }
    });
    // The page and the stale-pass alert must know an account that never gets to connect.
    for account in &config.accounts {
        let a = account.clone();
        let synced = db.write(move |c| sync::register(c, &a)).await?;
        metrics::last_success(&account.name, synced.unwrap_or_else(db::now));
    }
    let (stop, stopped) = tokio::sync::watch::channel(false);
    let watchers: Vec<_> = config
        .accounts
        .iter()
        .cloned()
        .map(|a| {
            tokio::spawn(watch::run(
                db.clone(),
                a,
                config.write_cap,
                config.llm.clone(),
                stopped.clone(),
            ))
        })
        .collect();
    if let Some(llm) = config.llm.clone() {
        tokio::spawn(ai::suggest_weekly(db.clone(), config.accounts.clone(), llm));
    }
    let app = web::router(db.clone(), &config);
    let mut web_stopped = stopped.clone();
    let server = tokio::spawn(async move {
        axum::serve(listener, app)
            .with_graceful_shutdown(async move {
                let _ = web_stopped.changed().await;
            })
            .await
    });
    shutdown_signal().await;
    tracing::info!("shutting down");
    let _ = stop.send(true);
    let drained = async {
        for w in watchers {
            let _ = w.await;
        }
        let _ = server.await;
    };
    if tokio::time::timeout(std::time::Duration::from_secs(30), drained)
        .await
        .is_err()
    {
        tracing::warn!("shutdown timed out");
    }
    Ok(())
}
