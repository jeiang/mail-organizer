use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};

use anyhow::{Context, Result, bail};
use serde::Deserialize;

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Config {
    pub db: PathBuf,
    #[serde(default = "default_listen")]
    pub listen: String,
    #[serde(default = "default_metrics_listen")]
    pub metrics_listen: String,
    /// Host names besides the listen address and loopback that the web UI answers, for a reverse proxy that passes its Host header.
    #[serde(default)]
    pub allowed_hosts: Vec<String>,
    #[serde(default = "default_write_cap")]
    pub write_cap: usize,
    #[serde(default)]
    pub trace_url_template: String,
    #[serde(default)]
    pub telemetry: TelemetryConfig,
    /// The routing-tree stage; off when absent.
    #[serde(default)]
    pub llm: Option<LlmConfig>,
    #[serde(default, rename = "account")]
    pub accounts: Vec<Account>,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct TelemetryConfig {
    #[serde(default)]
    pub enabled: bool,
    #[serde(default = "default_endpoint")]
    pub endpoint: String,
    #[serde(default = "default_service_name")]
    pub service_name: String,
    #[serde(default = "default_sample_ratio")]
    pub sample_ratio: f64,
}

impl Default for TelemetryConfig {
    fn default() -> Self {
        Self {
            enabled: false,
            endpoint: default_endpoint(),
            service_name: default_service_name(),
            sample_ratio: default_sample_ratio(),
        }
    }
}

#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct LlmConfig {
    /// Cloudflare account ID whose Workers AI runs the model.
    pub account_id: String,
    /// File holding a Workers AI API token.
    pub api_token_file: PathBuf,
    /// Model asked and stored with each verdict.
    #[serde(default)]
    pub model: Model,
    #[serde(default)]
    pub auto_file: bool,
    /// Lowest path probability that counts as confident, which auto_file files.
    #[serde(default = "default_llm_threshold")]
    pub threshold: f64,
    /// Neurons the model may spend per day on the tokens it reads.
    #[serde(default = "default_llm_budget")]
    pub budget: f64,
    /// Accounts' own thresholds, from `account.threshold`.
    #[serde(skip)]
    pub account_thresholds: HashMap<String, f64>,
}

impl LlmConfig {
    pub fn threshold_for(&self, account: &str) -> f64 {
        self.account_thresholds
            .get(account)
            .copied()
            .unwrap_or(self.threshold)
    }

    /// Read per call, so a rotated token needs no restart.
    pub fn token(&self) -> Result<String> {
        let path = &self.api_token_file;
        let raw = std::fs::read_to_string(path)
            .with_context(|| format!("reading the Workers AI token from {}", path.display()))?;
        let token = raw.trim().to_owned();
        if token.is_empty() {
            bail!("the Workers AI token file {} is empty", path.display());
        }
        Ok(token)
    }
}

fn default_llm_budget() -> f64 {
    9_000.0
}
fn default_llm_threshold() -> f64 {
    0.9
}

/// The Clef decision models on Workers AI.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum Model {
    Clef,
    #[default]
    ClefFlash,
}

impl Model {
    /// The model's name in the API path and in stored verdicts.
    pub fn as_str(self) -> &'static str {
        match self {
            Model::Clef => "clef",
            Model::ClefFlash => "clef-flash",
        }
    }

    /// Neurons billed per input token: the model's dollars per million tokens
    /// against Workers AI's $0.011 per 1,000 neurons.
    pub fn neurons_per_token(self) -> f64 {
        let price = match self {
            Model::Clef => 0.24,
            Model::ClefFlash => 0.038,
        };
        price / 11.0
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Preset {
    Icloud,
    Gmail,
}

impl Preset {
    pub fn as_str(self) -> &'static str {
        match self {
            Preset::Icloud => "icloud",
            Preset::Gmail => "gmail",
        }
    }

    pub fn host(self) -> &'static str {
        match self {
            Preset::Icloud => "imap.mail.me.com",
            Preset::Gmail => "imap.gmail.com",
        }
    }
}

#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Account {
    pub name: String,
    pub preset: Preset,
    pub login: String,
    pub password_file: PathBuf,
    /// Route with the email card (headers and Markdown body) instead of the plain text.
    #[serde(default)]
    pub card: bool,
    /// Routing-tree threshold for this account instead of `llm.threshold`.
    #[serde(default)]
    pub threshold: Option<f64>,
}

impl Account {
    /// Read at login time only, so commands that never log in need no secrets.
    pub fn password(&self) -> Result<String> {
        let raw = std::fs::read_to_string(&self.password_file)
            .with_context(|| format!("reading the password file of account {}", self.name))?;
        let password = raw.trim_end_matches(['\r', '\n']).to_owned();
        if password.is_empty() {
            bail!("the password file of account {} is empty", self.name);
        }
        Ok(password)
    }
}

fn default_listen() -> String {
    "127.0.0.1:8490".into()
}
fn default_metrics_listen() -> String {
    "127.0.0.1:9490".into()
}
fn default_write_cap() -> usize {
    100
}
fn default_endpoint() -> String {
    "http://127.0.0.1:4318".into()
}
fn default_service_name() -> String {
    "mail-organizer".into()
}
fn default_sample_ratio() -> f64 {
    1.0
}

impl Config {
    pub fn load(path: &Path) -> Result<Self> {
        let text = std::fs::read_to_string(path)
            .with_context(|| format!("reading config {}", path.display()))?;
        let mut config: Config =
            toml::from_str(&text).with_context(|| format!("parsing config {}", path.display()))?;
        let mut names = HashSet::new();
        for a in &config.accounts {
            if a.name.is_empty() || !names.insert(a.name.as_str()) {
                bail!("account names must be non-empty and unique: {:?}", a.name);
            }
        }
        if !(0.0..=1.0).contains(&config.telemetry.sample_ratio) {
            bail!("telemetry.sample_ratio must be within 0.0..=1.0");
        }
        let valid = |t: f64| t > 0.0 && t <= 1.0;
        if config.llm.as_ref().is_some_and(|l| !valid(l.threshold))
            || config
                .accounts
                .iter()
                .any(|a| a.threshold.is_some_and(|t| !valid(t)))
        {
            bail!("thresholds must be within 0.0 (exclusive) and 1.0");
        }
        if let Some(llm) = &mut config.llm {
            if llm.account_id.is_empty() {
                bail!("llm.account_id must be the Cloudflare account ID");
            }
            if llm.budget <= 0.0 {
                bail!("llm.budget must be above 0 neurons");
            }
            llm.account_thresholds = config
                .accounts
                .iter()
                .filter_map(|a| Some((a.name.clone(), a.threshold?)))
                .collect();
        }
        if config.write_cap == 0 {
            bail!("write_cap must be at least 1");
        }
        Ok(config)
    }

    pub fn account(&self, name: &str) -> Result<&Account> {
        self.accounts
            .iter()
            .find(|a| a.name == name)
            .with_context(|| format!("unknown account {name:?}"))
    }

    /// The named account, or all of them.
    pub fn select(&self, name: Option<&str>) -> Result<Vec<Account>> {
        match name {
            Some(n) => Ok(vec![self.account(n)?.clone()]),
            None => Ok(self.accounts.clone()),
        }
    }
}
