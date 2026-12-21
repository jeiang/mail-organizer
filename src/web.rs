//! The web UI: one page with Inbox triage, review of automatic filing, and the
//! rules, driven from the keyboard.

mod inbox;
mod review;

pub use review::import as import_suggestions;
pub use review::queue_accepted;

use std::collections::BTreeMap;
use std::sync::Arc;

use axum::extract::{DefaultBodyLimit, State};
use axum::http::StatusCode;
use axum::response::{IntoResponse, Redirect, Response};
use axum::{
    Router,
    routing::{get, post},
};
use maud::{DOCTYPE, Markup, PreEscaped, html};
use rusqlite::types::ValueRef;
use rusqlite::{Connection, OptionalExtension, Row, params_from_iter};
use serde_json::Value;

use crate::config::Config;
use crate::db::{self, Db};
use crate::rules;

#[derive(Clone)]
struct App {
    db: Db,
    trace_url: Arc<str>,
    csrf: Arc<str>,
    listen_host: Arc<str>,
    allowed_hosts: Arc<[String]>,
    accounts: Arc<[crate::config::Account]>,
}

pub fn router(db: Db, config: &Config) -> Router {
    let mut token = [0; 32];
    rustls::crypto::ring::default_provider()
        .secure_random
        .fill(&mut token)
        .expect("secure randomness");
    let app = App {
        db,
        csrf: hex::encode(token).into(),
        listen_host: config
            .listen
            .parse::<std::net::SocketAddr>()
            .map(|a| a.ip().to_string())
            .unwrap_or_else(|_| "127.0.0.1".into())
            .into(),
        allowed_hosts: config
            .allowed_hosts
            .iter()
            .map(|h| h.to_ascii_lowercase())
            .collect(),
        trace_url: config.trace_url_template.as_str().into(),
        accounts: config.accounts.clone().into(),
    };
    Router::new()
        .route("/", get(page))
        .route("/app.js", get(script))
        .route("/status", get(status))
        .route("/refresh", post(refresh))
        .merge(inbox::routes())
        .merge(review::routes())
        .layer(DefaultBodyLimit::max(262_144))
        .layer(axum::middleware::from_fn_with_state(app.clone(), protect))
        .layer(axum::middleware::from_fn(crate::telemetry::track_http))
        .with_state(app)
}

struct Failure(anyhow::Error);

impl<E: Into<anyhow::Error>> From<E> for Failure {
    fn from(e: E) -> Self {
        Self(e.into())
    }
}

impl IntoResponse for Failure {
    fn into_response(self) -> Response {
        tracing::error!("web request failed: {:#}", self.0);
        (StatusCode::INTERNAL_SERVER_ERROR, "internal error").into_response()
    }
}

/// Any SQLite value as display text; NULL is empty.
fn text(r: &Row<'_>, i: usize) -> rusqlite::Result<String> {
    Ok(match r.get_ref(i)? {
        ValueRef::Null => String::new(),
        ValueRef::Integer(n) => n.to_string(),
        ValueRef::Real(f) => f.to_string(),
        ValueRef::Text(t) | ValueRef::Blob(t) => String::from_utf8_lossy(t).into_owned(),
    })
}

fn rows(c: &Connection, sql: &str, params: &[String]) -> anyhow::Result<Vec<Vec<String>>> {
    let mut stmt = c.prepare(sql)?;
    let n = stmt.column_count();
    let out = stmt
        .query_map(params_from_iter(params), |r| {
            (0..n).map(|i| text(r, i)).collect()
        })?
        .collect::<rusqlite::Result<_>>()?;
    Ok(out)
}

/// UTC `YYYY-MM-DD HH:MM` from Unix seconds.
fn when(ts: &str) -> String {
    let Ok(ts) = ts.parse::<f64>() else {
        return String::new();
    };
    let secs = ts as i64;
    let (days, rem) = (secs.div_euclid(86400), secs.rem_euclid(86400));
    let z = days + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z - era * 146_097;
    let yoe = (doe - doe / 1460 + doe / 36524 - doe / 146_096) / 365;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let m = if mp < 10 { mp + 3 } else { mp - 9 };
    let y = yoe + era * 400 + i64::from(m <= 2);
    format!(
        "{y:04}-{m:02}-{d:02} {:02}:{:02} UTC",
        rem / 3600,
        rem % 3600 / 60
    )
}

/// A timestamp the script shows as relative time, with the date as its tooltip.
fn time(ts: &str) -> Markup {
    html! { time data-ts=(ts) title=(when(ts)) { (when(ts)) } }
}

fn subject_text(subject: &str) -> &str {
    if subject.trim().is_empty() {
        "(No subject)"
    } else {
        subject
    }
}

fn stage_label(stage: &str) -> &str {
    match stage {
        "operator" => "your rule",
        "learned" => "learned pattern",
        "model" => "learned guess",
        "similar" => "similar mail",
        "ai" | "routing tree" => "AI suggestion",
        "manual" => "your move",
        "refile" => "your re-sort",
        "retention" => "retention rule",
        "none" => "no match",
        "knn" => "similar mail (imported)",
        "llm" => "AI (imported)",
        "correction" => "correction (imported)",
        "fallback" => "fallback (imported)",
        other => other,
    }
}

/// Everything the page shows, read on one connection.
struct PageData {
    mode: db::Mode,
    accounts: Vec<Vec<String>>,
    inbox: Vec<inbox::Message>,
    folders: BTreeMap<String, Vec<String>>,
    review: review::Review,
    rules: Vec<Vec<String>>,
}

async fn page(State(app): State<App>) -> Result<Markup, Failure> {
    let names: Vec<String> = app.accounts.iter().map(|a| a.name.clone()).collect();
    let data = app
        .db
        .read(move |c| {
            let mut folders = BTreeMap::new();
            for a in &names {
                folders.insert(a.clone(), rules::destinations(c, a)?);
            }
            Ok(PageData {
                mode: db::mode(c)?,
                accounts: accounts(c)?,
                inbox: inbox::load(c)?,
                folders,
                review: review::load(c, &names)?,
                rules: rows(
                    c,
                    "SELECT r.position, r.id, r.account, r.action, r.dest, r.conditions, \
                     (SELECT COUNT(*) FROM decisions d WHERE d.stage IN ('operator', 'retention') AND d.key = r.id) \
                     FROM rules r ORDER BY r.position",
                    &[],
                )?,
            })
        })
        .await?;
    let version = version(&data.accounts, data.inbox.len());
    Ok(html! {
        (DOCTYPE)
        html lang="en" {
            head {
                meta charset="utf-8";
                meta name="viewport" content="width=device-width, initial-scale=1";
                title { "mail-organizer" }
                style { (PreEscaped(STYLE)) }
                script type="module" src="/app.js" {}
            }
            body data-version=(version) {
                header class="top" {
                    strong { "mail-organizer" }
                    nav {
                        a href="#inbox" data-tab="inbox" { "Inbox " span class="count" data-count="inbox" { (data.inbox.len()) } " " kbd { "1" } }
                        a href="#review" data-tab="review" { "Check filing " span class="count" data-count="review" { (data.review.total) } " " kbd { "2" } }
                        a href="#rules" data-tab="rules" { "Rules " kbd { "3" } }
                    }
                    div id="status" aria-live="polite" {
                        @for a in &data.accounts {
                            span class="acct" {
                                @if !a[2].is_empty() { span class="dot err" {} }
                                (a[0]) " " (time(&a[1]))
                                @if !a[2].is_empty() {
                                    @let (at, msg) = a[2].split_once('\t').unwrap_or(("", &a[2]));
                                    " " span class="error" title=(when(at)) { (msg) }
                                }
                            }
                        }
                        @if data.mode != db::Mode::Live {
                            span class="badge shadow" { "preview only" }
                        }
                    }
                    form method="post" action="/refresh" data-js {
                        input type="hidden" name="csrf" value=(app.csrf.as_ref());
                        button type="submit" id="refresh" { "Refresh " kbd { "r" } }
                    }
                }
                main {
                    (inbox::render(&app, &data.inbox))
                    (review::render(&app, &data.review))
                    section id="rules" aria-label="Rules" {
                        h2 { "Rules" }
                        p class="mute" { "First match wins, before anything learned. Change them with " code { "mail-organizer rules export" } " and " code { "rules import" } "." }
                        table {
                            thead { tr { th { "#" } th { "Rule" } th { "Account" } th { "Does" } th { "When" } th class="num" { "Hits" } } }
                            tbody { @for r in &data.rules {
                                tr {
                                    td { (r[0]) } td { (r[1]) } td { @if r[2].is_empty() { "all" } @else { (r[2]) } }
                                    td { @if r[3] == "delete" { "Trash" } @else { "→ " (r[4]) } }
                                    td { code { (r[5]) } } td class="num" { (r[6]) }
                                }
                            } }
                        }
                    }
                }
                dialog id="picker" {
                    input id="picker-q" placeholder="Move to… type to filter, Enter to pick" autocomplete="off" aria-label="Folder";
                    ul id="picker-list" role="listbox" {}
                }
                div id="toast" role="status" {}
                div id="help" hidden {
                    p { kbd { "1" } kbd { "2" } kbd { "3" } " switch · " kbd { "j" } kbd { "k" } " next/previous · " kbd { "y" } " yes / move · " kbd { "n" } " no · " kbd { "o" } " show messages · " kbd { "m" } " move to… · " kbd { "c" } " create folder · " kbd { "t" } " retry · " kbd { "u" } " undo · " kbd { "r" } " refresh · " kbd { "?" } " this help" }
                }
                script type="application/json" id="folders" { (PreEscaped(serde_json::to_string(&data.folders)?.replace("</", "<\\/"))) }
            }
        }
    })
}

fn accounts(c: &Connection) -> anyhow::Result<Vec<Vec<String>>> {
    rows(
        c,
        "SELECT a.name, a.last_sync_at, COALESCE((SELECT value FROM state WHERE key = 'error:' || a.name), '') \
         FROM accounts a ORDER BY a.name",
        &[],
    )
}

/// Changes whenever a sync finishes or fails, or the Inbox changes size, so
/// the page knows to reload its lists.
fn version(accounts: &[Vec<String>], inbox: usize) -> String {
    let mut v = inbox.to_string();
    for a in accounts {
        v.push_str(&format!("|{}|{}", a[1], a[2]));
    }
    v
}

async fn status(State(app): State<App>) -> Result<axum::Json<Value>, Failure> {
    let version = app
        .db
        .read(|c| {
            let inbox: i64 = c.query_row(
                "SELECT COUNT(*) FROM messages WHERE gone_at IS NULL AND in_inbox = 1 AND sent = 0",
                [],
                |r| r.get(0),
            )?;
            Ok(version(&accounts(c)?, inbox as usize))
        })
        .await?;
    Ok(axum::Json(serde_json::json!({ "version": version })))
}

async fn script() -> impl IntoResponse {
    (
        [("content-type", "text/javascript; charset=utf-8")],
        include_str!("web/app.js"),
    )
}

const STYLE: &str = include_str!("web/app.css");

/// A script request (`js=1`) gets 204; a plain form post goes back to `to`.
fn done(js: bool, to: &str) -> Response {
    if js {
        StatusCode::NO_CONTENT.into_response()
    } else {
        Redirect::to(to).into_response()
    }
}

fn refused(what: &str, e: anyhow::Error) -> Response {
    tracing::error!(error = format!("{e:#}"), "refused {what}");
    (StatusCode::UNPROCESSABLE_ENTITY, format!("{what}: {e}")).into_response()
}

/// Queues the owner's filing of `ids` into `folder` and applies it on a
/// connection of its own, so the page shows the move at once instead of after
/// the watcher's next pass. `create` makes the folder first. Returns the queued
/// decisions and, when the move could be tried now, what became of them; anything
/// left pending is the watcher's to retry.
async fn file_now(
    app: &App,
    account: &crate::config::Account,
    ids: &[i64],
    folder: &str,
    create: bool,
) -> anyhow::Result<(Vec<i64>, Option<crate::apply::Outcome>)> {
    if create {
        crate::sync::create_folder(account, folder).await?;
    }
    // Held across the apply, so the watcher cannot move the same mail too.
    let _mutation = app.db.mutations.write().await;
    let (folder, ids, name) = (folder.to_owned(), ids.to_vec(), account.name.clone());
    let queued = app
        .db
        .write(move |c| queue_file(c, &name, &ids, &folder, create))
        .await?;
    if queued.is_empty() {
        return Ok((queued, None));
    }
    let applied = async {
        let mut imap = crate::imap::Imap::connect(account).await?;
        let out = crate::apply::apply_locked(
            &app.db,
            &mut imap,
            account,
            queued.len(),
            None,
            Some(&queued),
        )
        .await;
        imap.logout().await;
        out
    }
    .await;
    match applied {
        Ok(out) => Ok((queued, Some(out))),
        Err(e) => {
            tracing::warn!(
                error = format!("{e:#}"),
                "applying now failed; the next pass will"
            );
            Ok((queued, None))
        }
    }
}

/// Queues one filing per message: the owner's move from the inbox, or a re-sort
/// recorded with the folder it leaves. A message already in the destination is
/// left alone. Returns the queued decision ids.
fn queue_file(
    c: &mut Connection,
    account: &str,
    ids: &[i64],
    folder: &str,
    create: bool,
) -> anyhow::Result<Vec<i64>> {
    if !create {
        anyhow::ensure!(
            rules::destinations(c, account)?.iter().any(|f| f == folder),
            "{folder} does not exist in {account}."
        );
    }
    let now = db::now();
    let tx = c.transaction()?;
    let mut queued = Vec::new();
    for id in ids {
        let Some((in_inbox, from)) = tx
            .query_row(
                "SELECT in_inbox, COALESCE(folder, '') FROM messages \
                 WHERE id = ?1 AND gone_at IS NULL AND sent = 0",
                [id],
                |r| Ok((r.get::<_, bool>(0)?, r.get::<_, String>(1)?)),
            )
            .optional()?
        else {
            continue;
        };
        if !in_inbox && from == folder {
            continue;
        }
        let m = tx.query_row(
            &format!(
                "SELECT {} FROM messages m WHERE m.id = ?1",
                rules::MESSAGE_COLUMNS
            ),
            [id],
            rules::Message::from_row,
        )?;
        tx.execute(
            "UPDATE decisions SET apply_state = 'skipped', apply_error = 'superseded' \
             WHERE message_id = ?1 AND apply_state = 'pending'",
            [id],
        )?;
        let d = crate::router::Decision {
            stage: if in_inbox {
                crate::apply::MANUAL
            } else {
                crate::apply::REFILE
            },
            action: "file",
            dest: Some(folder.to_owned()),
            key: None,
            confidence: None,
            // A Gmail message with several labels has no folder to leave.
            detail: if in_inbox || from.is_empty() {
                serde_json::json!({})
            } else {
                serde_json::json!({ "from": from })
            },
        };
        queued.push(crate::router::record(&tx, &m, &d, now, Some("pending"))?);
    }
    tx.commit()?;
    Ok(queued)
}

/// Why the queued moves were left where they were, as recorded by the guard or
/// the server.
async fn reason(app: &App, ids: &[i64]) -> String {
    let ids = ids.to_vec();
    let error = app
        .db
        .read(move |c| {
            let only = serde_json::to_string(&ids)?;
            Ok(c.query_row(
                "SELECT COALESCE(apply_error, '') FROM decisions \
                 WHERE id IN (SELECT value FROM json_each(?1)) \
                 AND apply_state IN ('skipped', 'failed') ORDER BY id LIMIT 1",
                [&only],
                |r| r.get::<_, String>(0),
            )
            .optional()?)
        })
        .await
        .ok()
        .flatten()
        .unwrap_or_default();
    match error.as_str() {
        "flagged" => "it is flagged, so it stays".into(),
        "unseen" => "it is still unread".into(),
        "left_inbox" => "it is no longer in the inbox".into(),
        "missing" | "gone" => "the server no longer has it".into(),
        "uidvalidity" => "the mailbox was re-indexed, so try again".into(),
        "destination" => "that folder is no longer on the server".into(),
        "rule_changed" => "the rule that filed it changed, so try again".into(),
        "" => "the server did not take it".into(),
        other => other.to_owned(),
    }
}

/// A refusal the page shows as it is, because the reason is the message.
async fn not_moved(app: &App, ids: &[i64]) -> Response {
    (
        StatusCode::UNPROCESSABLE_ENTITY,
        format!("Not moved: {}.", reason(app, ids).await),
    )
        .into_response()
}

async fn refresh(
    State(app): State<App>,
    axum::Form(form): axum::Form<BTreeMap<String, String>>,
) -> Response {
    if !valid_csrf(
        &app,
        form.get("csrf").map(String::as_str).unwrap_or_default(),
    ) {
        return StatusCode::FORBIDDEN.into_response();
    }
    app.db.refresh.send_replace(());
    done(form.contains_key("js"), "/")
}

fn valid_csrf(app: &App, supplied: &str) -> bool {
    supplied.len() == app.csrf.len()
        && supplied
            .bytes()
            .zip(app.csrf.bytes())
            .fold(0, |diff, (a, b)| diff | (a ^ b))
            == 0
}

/// Refuses DNS rebinding: only loopback, the listen address and the configured hosts are served.
fn trusted_host(host: &str, listen_host: &str, allowed_hosts: &[String]) -> bool {
    host == "localhost"
        || host == listen_host
        || allowed_hosts.iter().any(|h| h == host)
        || host
            .parse::<std::net::IpAddr>()
            .is_ok_and(|ip| ip.is_loopback())
}

async fn protect(
    State(app): State<App>,
    request: axum::extract::Request,
    next: axum::middleware::Next,
) -> Response {
    let authority = request
        .headers()
        .get("host")
        .and_then(|h| h.to_str().ok())
        .and_then(|h| h.parse::<axum::http::uri::Authority>().ok());
    let Some(authority) = authority else {
        return StatusCode::BAD_REQUEST.into_response();
    };
    let host = authority
        .host()
        .trim_matches(['[', ']'])
        .to_ascii_lowercase();
    if !trusted_host(&host, &app.listen_host, &app.allowed_hosts) {
        return StatusCode::FORBIDDEN.into_response();
    }
    if request.method() != axum::http::Method::GET && request.method() != axum::http::Method::HEAD {
        let origin_ok = request.headers().get("origin").is_none_or(|o| {
            o.to_str().is_ok_and(|o| {
                o == format!("http://{authority}") || o == format!("https://{authority}")
            })
        });
        if !origin_ok
            || request
                .headers()
                .get("sec-fetch-site")
                .is_some_and(|s| s == "cross-site")
        {
            return StatusCode::FORBIDDEN.into_response();
        }
    }
    let mut response = next.run(request).await;
    for (name, value) in [
        ("cache-control", "no-store"),
        ("x-content-type-options", "nosniff"),
        (
            "content-security-policy",
            "default-src 'self'; style-src 'unsafe-inline'; frame-ancestors 'none'; form-action 'self'; base-uri 'none'; object-src 'none'",
        ),
    ] {
        response.headers_mut().insert(
            axum::http::HeaderName::from_static(name),
            axum::http::HeaderValue::from_static(value),
        );
    }
    response
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn dates() {
        assert_eq!(when("0"), "1970-01-01 00:00 UTC");
        assert_eq!(when("1795534403.0"), "2026-11-24 15:33 UTC");
        assert_eq!(when(""), "");
    }

    #[test]
    fn hosts() {
        let allowed = ["mail.example.com".to_string()];
        for host in [
            "localhost",
            "127.0.0.1",
            "::1",
            "100.64.0.1",
            "mail.example.com",
        ] {
            assert!(trusted_host(host, "100.64.0.1", &allowed), "{host}");
        }
        for host in ["evil.example.com", "100.64.0.2", "example.com"] {
            assert!(!trusted_host(host, "100.64.0.1", &allowed), "{host}");
        }
        assert!(!trusted_host("mail.example.com", "::", &[]));
    }

    #[test]
    fn owners_move_is_a_resort_from_where_the_mail_is() {
        let mut c = Connection::open_in_memory().unwrap();
        db::migrate(&mut c).unwrap();
        c.execute_batch(
            "INSERT INTO accounts(name,preset) VALUES ('test','gmail');
            INSERT INTO mailboxes(id,account,name,imap_name,role) VALUES
              (1,'test','Alerts','Alerts','filed'),(2,'test','Marketing','Marketing','filed'),
              (3,'test','INBOX','INBOX','inbox');
            INSERT INTO messages(id,account,mailbox_id,uidvalidity,uid,digest,folder,in_inbox,first_seen) VALUES
              (1,'test',1,1,1,'a','Alerts',0,1),(2,'test',1,1,2,'b','Alerts',0,1),
              (3,'test',3,1,3,'c','Marketing',1,1);
            INSERT INTO decisions(message_id,account,ts,stage,action,dest,apply_state) VALUES
              (1,'test',1,'learned','file','Marketing','pending');",
        )
        .unwrap();
        let queued = queue_file(&mut c, "test", &[1, 3], "Marketing", false).unwrap();
        assert_eq!(queued.len(), 2);
        let rows = |c: &Connection| -> Vec<(i64, String, Option<String>)> {
            c.prepare(
                "SELECT message_id, stage, json_extract(detail, '$.from') FROM decisions \
                 WHERE apply_state = 'pending' ORDER BY id",
            )
            .unwrap()
            .query_map([], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)))
            .unwrap()
            .collect::<rusqlite::Result<_>>()
            .unwrap()
        };
        assert_eq!(
            rows(&c),
            [
                (1, "refile".into(), Some("Alerts".into())),
                (3, "manual".into(), None)
            ]
        );
        // The filing it replaces is superseded, and mail already in that folder stays put.
        let superseded: i64 = c
            .query_row(
                "SELECT COUNT(*) FROM decisions WHERE message_id = 1 AND apply_error = 'superseded'",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(superseded, 1);
        assert!(
            queue_file(&mut c, "test", &[2], "Alerts", false)
                .unwrap()
                .is_empty()
        );
        assert!(queue_file(&mut c, "test", &[1], "Nowhere", false).is_err());
    }
}
