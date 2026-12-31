//! Settings: which servers to connect to and which topics to follow on each.
//!
//! Secrets (access tokens, passwords) are never part of this file. They live in Windows Credential Manager,
//! looked up by the server's `id` (see `secrets.rs`).

use anyhow::{Context, Result, bail};
use serde::{Deserialize, Serialize};
use std::path::{Path, PathBuf};

pub const MAX_TOPIC_LEN: usize = 64;
pub const DEFAULT_HISTORY_LIMIT: usize = 500;
pub const MAX_HISTORY_LIMIT: usize = 5000;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "lowercase")]
pub enum AuthKind {
    /// Anonymous. Fine for ntfy.sh topics and for servers that allow public reads.
    #[default]
    None,
    /// An access token (starts with `tk_`), sent as a Bearer token.
    Token,
    /// A username and password, sent as HTTP Basic.
    Basic,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct Topic {
    pub name: String,
    pub enabled: bool,
    /// Messages below this priority (1 min to 5 max) are kept in the history but do not raise a notification.
    pub min_priority: u8,
}

impl Default for Topic {
    fn default() -> Self {
        Self { name: String::new(), enabled: true, min_priority: 1 }
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct Server {
    pub id: String,
    pub name: String,
    pub url: String,
    pub auth: AuthKind,
    pub username: String,
    pub enabled: bool,
    pub topics: Vec<Topic>,
}

impl Default for Server {
    fn default() -> Self {
        Self {
            id: String::new(),
            name: String::new(),
            url: String::new(),
            auth: AuthKind::None,
            username: String::new(),
            enabled: true,
            topics: Vec::new(),
        }
    }
}

impl Server {
    pub fn new_blank() -> Self {
        Self { id: uuid::Uuid::new_v4().simple().to_string(), name: "New server".into(), url: "https://ntfy.sh".into(), ..Self::default() }
    }

    pub fn display_name(&self) -> &str {
        if self.name.trim().is_empty() { &self.url } else { self.name.trim() }
    }

    /// Topics this client should be subscribed to right now.
    pub fn active_topics(&self) -> Vec<&Topic> {
        self.topics.iter().filter(|t| t.enabled).collect()
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct General {
    /// Set once the first-run default (start with Windows) has been applied, so a later "off" is respected.
    /// Whether it is on now is read from the registry, not from here.
    pub autostart_initialised: bool,
    pub keep_history: bool,
    pub history_limit: usize,
    /// Pause all notifications. Messages are still received and recorded.
    pub paused: bool,
}

impl Default for General {
    fn default() -> Self {
        Self { autostart_initialised: false, keep_history: true, history_limit: DEFAULT_HISTORY_LIMIT, paused: false }
    }
}

#[derive(Debug, Clone, PartialEq, Default, Serialize, Deserialize)]
#[serde(default)]
pub struct Config {
    pub general: General,
    #[serde(rename = "server")]
    pub servers: Vec<Server>,
}

impl Config {
    pub fn load(path: &Path) -> Result<Self> {
        match std::fs::read_to_string(path) {
            Ok(text) => toml::from_str(&text).with_context(|| format!("{} is not valid", path.display())),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(Self::default()),
            Err(e) => Err(e).with_context(|| format!("cannot read {}", path.display())),
        }
    }

    /// Writes to a temporary file and renames it, so a crash never leaves half a file.
    pub fn save(&self, path: &Path) -> Result<()> {
        let text = toml::to_string_pretty(self).context("cannot serialise the settings")?;
        write_atomic(path, text.as_bytes())
    }

    /// Everything wrong with these settings, in words a person can act on. Empty means fine.
    pub fn problems(&self) -> Vec<String> {
        let mut out = Vec::new();
        if self.general.history_limit == 0 || self.general.history_limit > MAX_HISTORY_LIMIT {
            out.push(format!("History size must be between 1 and {MAX_HISTORY_LIMIT}."));
        }
        let mut ids = std::collections::HashSet::new();
        for (i, s) in self.servers.iter().enumerate() {
            let label = if s.name.trim().is_empty() { format!("Server {}", i + 1) } else { s.name.trim().to_string() };
            if s.id.is_empty() || !ids.insert(s.id.as_str()) {
                out.push(format!("{label}: internal id missing or duplicated."));
            }
            if let Err(e) = normalise_url(&s.url) {
                out.push(format!("{label}: {e}"));
            }
            if s.auth == AuthKind::Basic && s.username.trim().is_empty() {
                out.push(format!("{label}: a username is needed for password sign-in."));
            }
            let mut seen = std::collections::HashSet::new();
            for t in &s.topics {
                if let Err(e) = validate_topic(&t.name) {
                    out.push(format!("{label}: topic '{}': {e}", shorten(&t.name, 20)));
                } else if !seen.insert(t.name.as_str()) {
                    out.push(format!("{label}: topic '{}' is listed twice.", t.name));
                }
                if !(1..=5).contains(&t.min_priority) {
                    out.push(format!("{label}: minimum priority must be 1 to 5."));
                }
            }
        }
        out
    }
}

fn shorten(s: &str, max: usize) -> String {
    if s.chars().count() <= max { s.to_string() } else { s.chars().take(max).collect::<String>() + "…" }
}

/// ntfy topic names are 1 to 64 characters of letters, digits, `_` and `-`. Anything else would change the request path.
pub fn validate_topic(name: &str) -> std::result::Result<(), String> {
    if name.is_empty() {
        return Err("a topic name is needed".into());
    }
    if name.len() > MAX_TOPIC_LEN {
        return Err(format!("topic names are at most {MAX_TOPIC_LEN} characters"));
    }
    if !name.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'_' || b == b'-') {
        return Err("use only letters, digits, - and _".into());
    }
    Ok(())
}

/// The server address in the form the client uses: `http` or `https`, no trailing slash, no credentials, query or fragment.
/// A sub-path (ntfy behind a reverse proxy) is kept.
pub fn normalise_url(input: &str) -> std::result::Result<String, String> {
    let trimmed = input.trim();
    if trimmed.is_empty() {
        return Err("a server address is needed".into());
    }
    let with_scheme = if trimmed.contains("://") { trimmed.to_string() } else { format!("https://{trimmed}") };
    let url = url::Url::parse(&with_scheme).map_err(|_| "that is not a valid address".to_string())?;
    if url.scheme() != "http" && url.scheme() != "https" {
        return Err("the address must start with http:// or https://".into());
    }
    if url.host_str().is_none_or(str::is_empty) {
        return Err("the address has no host name".into());
    }
    if !url.username().is_empty() || url.password().is_some() {
        return Err("do not put a user name or password in the address; choose a sign-in method instead".into());
    }
    if url.query().is_some() || url.fragment().is_some() {
        return Err("the address must not have a ? or # part".into());
    }
    Ok(url.as_str().trim_end_matches('/').to_string())
}

pub fn write_atomic(path: &Path, bytes: &[u8]) -> Result<()> {
    if let Some(dir) = path.parent() {
        std::fs::create_dir_all(dir).with_context(|| format!("cannot create {}", dir.display()))?;
    }
    let mut tmp = path.as_os_str().to_owned();
    tmp.push(".tmp");
    let tmp = PathBuf::from(tmp);
    std::fs::write(&tmp, bytes).with_context(|| format!("cannot write {}", tmp.display()))?;
    if let Err(e) = std::fs::rename(&tmp, path) {
        let _ = std::fs::remove_file(&tmp);
        bail!("cannot replace {}: {e}", path.display());
    }
    Ok(())
}

/// Where everything lives. Settings roam with the user profile; logs, history and state stay on this PC.
#[derive(Debug, Clone)]
pub struct AppDirs {
    pub config_file: PathBuf,
    pub state_file: PathBuf,
    pub history_file: PathBuf,
    pub log_dir: PathBuf,
    pub icon_file: PathBuf,
}

impl AppDirs {
    fn under(root: &Path) -> Self {
        let local = root.join("local");
        Self {
            config_file: root.join("config").join("config.toml"),
            state_file: local.join("state.json"),
            history_file: local.join("history.json"),
            log_dir: local.join("logs"),
            icon_file: local.join("icon.png"),
        }
    }

    /// The normal profile folders, or, if `NTFY_TRAY_HOME` is set, everything under that one folder
    /// (`config/` for settings, `local/` for the rest). That makes a portable install or a throwaway test run easy.
    pub fn discover() -> Result<Self> {
        if let Some(root) = std::env::var_os("NTFY_TRAY_HOME").filter(|v| !v.is_empty()) {
            return Ok(Self::under(Path::new(&root)));
        }
        let dirs = directories::ProjectDirs::from("", "", "ntfy-tray").context("cannot find the user profile folder")?;
        let local = dirs.data_local_dir().to_path_buf();
        Ok(Self {
            config_file: dirs.config_dir().join("config.toml"),
            state_file: local.join("state.json"),
            history_file: local.join("history.json"),
            log_dir: local.join("logs"),
            icon_file: local.join("icon.png"),
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_home_folder_keeps_everything_in_one_place() {
        let d = AppDirs::under(Path::new(r"C:\portable"));
        assert_eq!(d.config_file, Path::new(r"C:\portable\config\config.toml"));
        assert!(d.history_file.starts_with(r"C:\portable\local"));
        assert!(d.log_dir.starts_with(r"C:\portable\local"));
    }

    #[test]
    fn topics_allow_only_safe_characters() {
        for ok in ["a", "demo-alerts", "Alerts_2", &"x".repeat(64)] {
            assert!(validate_topic(ok).is_ok(), "{ok}");
        }
        for bad in ["", "has space", "a/b", "a,b", "a?b", "ünï", "a#b", "..", &"x".repeat(65)] {
            assert!(validate_topic(bad).is_err(), "{bad}");
        }
    }

    #[test]
    fn urls_are_normalised_and_unsafe_ones_refused() {
        assert_eq!(normalise_url("https://ntfy.sh/").unwrap(), "https://ntfy.sh");
        assert_eq!(normalise_url("ntfy.example.com").unwrap(), "https://ntfy.example.com");
        assert_eq!(normalise_url("  http://ntfy.example.invalid:8090  ").unwrap(), "http://ntfy.example.invalid:8090");
        assert_eq!(normalise_url("https://host/ntfy/").unwrap(), "https://host/ntfy");
        for bad in
            ["", "ftp://x", "file:///c:/x", "https://u:p@host", "https://host/?a=1", "https://host/#x", "http://", "javascript:alert(1)"]
        {
            assert!(normalise_url(bad).is_err(), "{bad}");
        }
    }

    #[test]
    fn a_missing_file_gives_the_defaults_and_a_round_trip_keeps_everything() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("config.toml");
        assert_eq!(Config::load(&path).unwrap(), Config::default());

        let mut cfg = Config::default();
        let mut s = Server::new_blank();
        s.name = "Home".into();
        s.url = "http://ntfy.example.invalid:8090".into();
        s.auth = AuthKind::Token;
        s.topics = vec![
            Topic { name: "mail".into(), enabled: true, min_priority: 3 },
            Topic { name: "backups".into(), enabled: false, min_priority: 1 },
        ];
        cfg.servers.push(s);
        cfg.general.paused = true;
        cfg.save(&path).unwrap();
        assert_eq!(Config::load(&path).unwrap(), cfg);
        assert!(!dir.path().join("config.toml.tmp").exists());
    }

    #[test]
    fn unknown_and_missing_keys_are_tolerated() {
        let cfg: Config =
            toml::from_str("[general]\nfuture_setting = 1\n[[server]]\nid='a'\nurl='https://ntfy.sh'\n[[server.topics]]\nname='x'\n")
                .unwrap();
        assert_eq!(cfg.servers.len(), 1);
        assert!(cfg.servers[0].enabled);
        assert!(cfg.servers[0].topics[0].enabled);
        assert_eq!(cfg.servers[0].topics[0].min_priority, 1);
    }

    #[test]
    fn a_broken_file_is_reported_not_replaced() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("config.toml");
        std::fs::write(&path, "this is [not toml").unwrap();
        assert!(Config::load(&path).is_err());
        assert_eq!(std::fs::read_to_string(&path).unwrap(), "this is [not toml");
    }

    #[test]
    fn problems_are_listed_in_plain_words() {
        let mut cfg = Config::default();
        assert!(cfg.problems().is_empty());
        let mut s = Server::new_blank();
        s.url = "ftp://x".into();
        s.auth = AuthKind::Basic;
        s.topics = vec![
            Topic { name: "bad topic".into(), ..Topic::default() },
            Topic { name: "ok".into(), ..Topic::default() },
            Topic { name: "ok".into(), ..Topic::default() },
        ];
        cfg.servers.push(s);
        let p = cfg.problems().join("\n");
        assert!(p.contains("http"), "{p}");
        assert!(p.contains("username"), "{p}");
        assert!(p.contains("letters, digits"), "{p}");
        assert!(p.contains("listed twice"), "{p}");
    }
}
