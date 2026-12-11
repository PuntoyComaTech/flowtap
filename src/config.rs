//! Configuration: `~/.config/flowtap/config.toml`, overridable by `FLOWTAP_*` env vars and
//! CLI flags. Every field has a default, so an absent file is a valid configuration.

use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};

use crate::error::{Error, Result};

/// Where a Google session may be taken from, tried in the configured order.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum SessionSource {
    /// Cookies from the T3 Code integrated browser (Electron partitions).
    T3code,
    /// Cookies from a Brave (Chromium) profile.
    Brave,
    /// An interactive sign-in in flowtap's own profile (visible window).
    Login,
}

impl std::str::FromStr for SessionSource {
    type Err = Error;
    fn from_str(s: &str) -> Result<Self> {
        match s {
            "t3code" | "t3" => Ok(Self::T3code),
            "brave" => Ok(Self::Brave),
            "login" => Ok(Self::Login),
            other => Err(Error::InvalidInput(format!(
                "unknown session source {other:?} (t3code, brave, login)"
            ))),
        }
    }
}

/// How batchexecute calls are sent.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "kebab-case")]
pub enum WireTransport {
    /// reqwest, with the cookies read live from flowtap's browser and a browser-minted token.
    #[default]
    Http,
    /// `fetch()` from inside the Flow page (the browser's own TLS and cookie jar).
    Page,
}

/// Browser settings.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct BrowserConfig {
    /// Chromium-based browser executable.
    pub executable: PathBuf,
    /// flowtap's own profile directory.
    pub profile_dir: PathBuf,
    /// `--password-store` value (how the browser encrypts its cookie store).
    pub password_store: String,
    /// Extra command line arguments.
    pub extra_args: Vec<String>,
    /// Seconds to wait for the browser to expose its `DevTools` port.
    pub launch_timeout_s: u64,
    /// Seconds a long-lived (library/MCP) browser may sit idle before it is closed.
    pub idle_close_s: u64,
}

impl Default for BrowserConfig {
    fn default() -> Self {
        Self {
            executable: PathBuf::from("/usr/bin/brave-origin"),
            profile_dir: data_dir().join("profile"),
            password_store: "gnome-libsecret".into(),
            extra_args: vec![],
            launch_timeout_s: 30,
            idle_close_s: 600,
        }
    }
}

/// Session import settings.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct SessionConfig {
    /// Sources in the order they are tried.
    pub sources: Vec<SessionSource>,
    /// T3 Code user data dir (holds `Local State` and `Partitions/`).
    pub t3code_dir: PathBuf,
    /// Secret Service `application` attribute of T3 Code's Electron safe storage.
    pub t3code_keyring_application: String,
    /// Brave profile directory to import from.
    pub brave_profile_dir: PathBuf,
    /// Secret Service `application` attribute of Brave's safe storage.
    pub brave_keyring_application: String,
    /// Seconds to wait for an interactive sign-in.
    pub login_timeout_s: u64,
}

impl Default for SessionConfig {
    fn default() -> Self {
        let home = home_dir();
        Self {
            sources: vec![
                SessionSource::T3code,
                SessionSource::Brave,
                SessionSource::Login,
            ],
            t3code_dir: home.join(".config/t3code-v2"),
            t3code_keyring_application: "t3code".into(),
            brave_profile_dir: home.join(".config/BraveSoftware/Brave-Origin/Profile 2"),
            brave_keyring_application: "brave".into(),
            login_timeout_s: 600,
        }
    }
}

/// Flow host settings.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct FlowConfig {
    /// Origin of the Flow app.
    pub origin: String,
    /// How batchexecute calls are sent.
    pub transport: WireTransport,
    /// Default project id for generations (created on first use when empty).
    pub default_project: Option<String>,
    /// Title of the project flowtap creates when none is configured.
    pub project_title: String,
    /// The account's Flow tier for price lookups (1, 2, 3); unset = inferred from the third
    /// plan code of the balance read (`nzlxg`), and a price lookup that still has no tier
    /// takes the highest listed price (images then require 0 on every tier).
    pub tier: Option<u8>,
}

impl Default for FlowConfig {
    fn default() -> Self {
        Self {
            origin: "https://flow.google.com".into(),
            transport: WireTransport::Http,
            default_project: None,
            project_title: "flowtap".into(),
            tier: None,
        }
    }
}

/// Spend safety.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct SpendConfig {
    /// Most credits one call may spend (0 = no spending at all).
    pub max_credits_per_call: u32,
    /// Most credits all calls may spend per local calendar day.
    pub max_credits_per_day: u32,
    /// Generations allowed at once across every flowtap process.
    pub concurrency: u32,
}

impl Default for SpendConfig {
    fn default() -> Self {
        Self {
            max_credits_per_call: 60,
            max_credits_per_day: 600,
            concurrency: 1,
        }
    }
}

/// Polling.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct PollConfig {
    pub initial_interval_s: f64,
    pub max_interval_s: f64,
    pub backoff: f64,
    pub timeout_s: u64,
}

impl Default for PollConfig {
    fn default() -> Self {
        Self {
            initial_interval_s: 5.0,
            max_interval_s: 20.0,
            backoff: 1.4,
            timeout_s: 900,
        }
    }
}

/// Defaults for generations (the factory's: 9:16, 360p, source duration).
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct Defaults {
    pub aspect: String,
    pub resolution: String,
    pub download_dir: PathBuf,
}

impl Default for Defaults {
    fn default() -> Self {
        Self {
            aspect: "9:16".into(),
            resolution: "360p".into(),
            download_dir: data_dir().join("downloads"),
        }
    }
}

/// The whole configuration.
#[derive(Debug, Clone, Serialize, Deserialize, Default)]
#[serde(default)]
pub struct Config {
    pub browser: BrowserConfig,
    pub session: SessionConfig,
    pub flow: FlowConfig,
    pub spend: SpendConfig,
    pub poll: PollConfig,
    pub defaults: Defaults,
    /// Directory for the ledger, templates and locks.
    pub data_dir: PathBuf,
}

impl Config {
    /// Load from `path`, or the default location; a missing file gives the defaults.
    pub fn load(path: Option<&Path>) -> Result<Self> {
        let path = path.map_or_else(config_path, Path::to_path_buf);
        let mut cfg: Config = if path.exists() {
            let text = std::fs::read_to_string(&path)?;
            toml::from_str(&text).map_err(|e| Error::Config(format!("{}: {e}", path.display())))?
        } else {
            Config::default()
        };
        if cfg.data_dir.as_os_str().is_empty() {
            cfg.data_dir = data_dir();
        }
        cfg.apply_env();
        cfg.expand();
        Ok(cfg)
    }

    fn apply_env(&mut self) {
        if let Ok(v) = std::env::var("FLOWTAP_BROWSER") {
            self.browser.executable = PathBuf::from(v);
        }
        if let Ok(v) = std::env::var("FLOWTAP_PROFILE_DIR") {
            self.browser.profile_dir = PathBuf::from(v);
        }
        if let Ok(v) = std::env::var("FLOWTAP_DATA_DIR") {
            self.data_dir = PathBuf::from(v);
        }
        if let Ok(v) = std::env::var("FLOWTAP_PROJECT") {
            self.flow.default_project = Some(v);
        }
        if let Ok(v) = std::env::var("FLOWTAP_MAX_CREDITS_PER_CALL")
            && let Ok(n) = v.parse()
        {
            self.spend.max_credits_per_call = n;
        }
        if let Ok(v) = std::env::var("FLOWTAP_MAX_CREDITS_PER_DAY")
            && let Ok(n) = v.parse()
        {
            self.spend.max_credits_per_day = n;
        }
    }

    fn expand(&mut self) {
        for p in [
            &mut self.browser.profile_dir,
            &mut self.session.t3code_dir,
            &mut self.session.brave_profile_dir,
            &mut self.defaults.download_dir,
            &mut self.data_dir,
        ] {
            *p = expand_tilde(p);
        }
    }

    /// The ledger database path.
    #[must_use]
    pub fn ledger_path(&self) -> PathBuf {
        self.data_dir.join("ledger.sqlite3")
    }

    /// Directory of captured request templates.
    #[must_use]
    pub fn templates_dir(&self) -> PathBuf {
        self.data_dir.join("templates")
    }

    /// Directory of cross-process locks.
    #[must_use]
    pub fn locks_dir(&self) -> PathBuf {
        self.data_dir.join("locks")
    }

    /// Render as TOML (for `flowtap config show`).
    #[must_use]
    pub fn to_toml(&self) -> String {
        toml::to_string_pretty(self).unwrap_or_default()
    }
}

/// The user's home directory.
#[must_use]
pub fn home_dir() -> PathBuf {
    directories::BaseDirs::new().map_or_else(|| PathBuf::from("."), |b| b.home_dir().to_path_buf())
}

/// `~/.local/share/flowtap` (XDG data dir).
#[must_use]
pub fn data_dir() -> PathBuf {
    directories::BaseDirs::new().map_or_else(
        || PathBuf::from(".flowtap"),
        |b| b.data_dir().join("flowtap"),
    )
}

/// `~/.config/flowtap/config.toml`.
#[must_use]
pub fn config_path() -> PathBuf {
    if let Ok(p) = std::env::var("FLOWTAP_CONFIG") {
        return PathBuf::from(p);
    }
    directories::BaseDirs::new().map_or_else(
        || PathBuf::from("flowtap.toml"),
        |b| b.config_dir().join("flowtap/config.toml"),
    )
}

fn expand_tilde(p: &Path) -> PathBuf {
    match p.to_str() {
        Some("~") => home_dir(),
        Some(s) if s.starts_with("~/") => home_dir().join(&s[2..]),
        _ => p.to_path_buf(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn empty_file_gives_defaults() {
        let cfg: Config = toml::from_str("").unwrap();
        assert_eq!(cfg.spend.concurrency, 1);
        assert_eq!(
            cfg.session.sources,
            vec![
                SessionSource::T3code,
                SessionSource::Brave,
                SessionSource::Login
            ]
        );
        assert_eq!(cfg.defaults.aspect, "9:16");
    }

    #[test]
    fn partial_file_overrides() {
        let cfg: Config =
            toml::from_str("[spend]\nmax_credits_per_day = 10\n[session]\nsources = [\"brave\"]\n")
                .unwrap();
        assert_eq!(cfg.spend.max_credits_per_day, 10);
        assert_eq!(cfg.spend.max_credits_per_call, 60);
        assert_eq!(cfg.session.sources, vec![SessionSource::Brave]);
    }

    #[test]
    fn tilde_expands() {
        assert_eq!(expand_tilde(Path::new("~/x")), home_dir().join("x"));
        assert_eq!(expand_tilde(Path::new("/abs")), PathBuf::from("/abs"));
    }
}
