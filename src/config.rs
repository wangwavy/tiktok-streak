use anyhow::{Context, Result, anyhow};
use chrono::Local;
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use std::fs::{self, File};
use std::io::Write;
use std::net::{Ipv4Addr, Ipv6Addr};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};

static TMP_COUNTER: AtomicU64 = AtomicU64::new(0);

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Config {
    #[serde(default = "default_message")]
    pub message: String,
    #[serde(default)]
    pub randomize: bool,
    #[serde(default)]
    pub random_messages: Vec<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub browser_path: Option<String>,
    #[serde(default)]
    pub webhook_url: String,
    #[serde(default)]
    pub notify_on_success: bool,
    #[serde(default)]
    pub schedule: ScheduleConfig,
    #[serde(default)]
    pub targets: Vec<Target>,
}

impl Default for Config {
    fn default() -> Self {
        Self {
            message: default_message(),
            randomize: false,
            random_messages: vec![default_message()],
            browser_path: None,
            webhook_url: String::new(),
            notify_on_success: false,
            schedule: ScheduleConfig::default(),
            targets: Vec::new(),
        }
    }
}

fn default_message() -> String {
    "🔥".to_string()
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct ScheduleConfig {
    #[serde(default = "default_true")]
    pub enabled: bool,
    /// Daily trigger time in 24-hour `HH:MM` format (defaults to `00:00` / 12:00 AM).
    #[serde(default = "default_schedule_time")]
    pub time: String,
    /// Also trigger shortly after logon/boot so missed runs execute on first boot.
    #[serde(default = "default_true")]
    pub run_on_boot: bool,
    /// Optional: wake sleeping PC to run at scheduled time.
    #[serde(default)]
    pub wake_to_run: bool,
    /// Scheduled Task name (Windows Task Scheduler).
    #[serde(default = "default_task_name")]
    pub task_name: String,
}

impl Default for ScheduleConfig {
    fn default() -> Self {
        Self {
            enabled: true,
            time: default_schedule_time(),
            run_on_boot: true,
            wake_to_run: false,
            task_name: default_task_name(),
        }
    }
}

fn default_schedule_time() -> String {
    "00:00".to_string()
}

fn default_task_name() -> String {
    "TikTokStreak".to_string()
}

fn default_true() -> bool {
    true
}

impl ScheduleConfig {
    pub fn normalize(&mut self) {
        self.time = self.time.trim().to_string();
        self.task_name = self.task_name.trim().to_string();
    }

    pub fn parse_hh_mm(&self) -> Result<(u8, u8)> {
        let trimmed = self.time.trim();
        let parts: Vec<&str> = trimmed.split(':').collect();
        if parts.len() != 2 || parts[0].len() != 2 || parts[1].len() != 2 {
            return Err(anyhow!(
                "Invalid schedule.time {:?}: expected 24-hour HH:MM (e.g. \"00:00\" or \"09:30\")",
                self.time
            ));
        }
        let hour: u8 = parts[0]
            .parse()
            .map_err(|_| anyhow!("Invalid hour in schedule.time {:?}", self.time))?;
        let minute: u8 = parts[1]
            .parse()
            .map_err(|_| anyhow!("Invalid minute in schedule.time {:?}", self.time))?;
        if hour > 23 || minute > 59 {
            return Err(anyhow!(
                "Out-of-range schedule.time {:?}: hour must be 00-23, minute 00-59",
                self.time
            ));
        }
        Ok((hour, minute))
    }

    pub fn validate(&self) -> Result<()> {
        let _ = self.parse_hh_mm()?;
        if self.task_name.is_empty()
            || self.task_name.len() > 64
            || !self
                .task_name
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_')
        {
            return Err(anyhow!(
                "Invalid schedule.task_name {:?}: must be 1-64 ASCII letters, digits, '-' or '_'",
                self.task_name
            ));
        }
        Ok(())
    }

    pub fn signature(&self, exe_path: &Path, base_dir: &Path) -> String {
        format!(
            "v3|{}|{}|{}|{}|{}|{}",
            self.task_name,
            self.time,
            self.run_on_boot,
            self.wake_to_run,
            exe_path.display(),
            base_dir.display()
        )
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Target {
    pub label: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub user_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub conversation_id: Option<String>,
    #[serde(default, skip_serializing_if = "is_false")]
    pub is_group: bool,
    #[serde(default = "default_true")]
    pub enabled: bool,
}

fn is_false(v: &bool) -> bool {
    !*v
}

impl Target {
    pub fn normalize(&mut self) {
        self.label = self.label.trim().to_string();
        self.user_id = self
            .user_id
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_string);
        self.conversation_id = self
            .conversation_id
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_string);
    }

    /// Stable key used in `state.json` (never depends on mutable @handle or display name).
    pub fn state_key(&self) -> String {
        if let Some(cid) = &self.conversation_id
            && !cid.is_empty()
        {
            return format!("cid:{cid}");
        }
        if let Some(uid) = &self.user_id
            && !uid.is_empty()
        {
            return format!("uid:{uid}");
        }
        format!("label:{}", self.label)
    }

    pub fn validate(&self) -> Result<()> {
        if self.label.is_empty() {
            return Err(anyhow!("Target has an empty label"));
        }
        if self.is_group && self.conversation_id.is_none() {
            return Err(anyhow!(
                "Group target {:?} must define `conversation_id`",
                self.label
            ));
        }
        if self.conversation_id.is_none() && self.user_id.is_none() {
            return Err(anyhow!(
                "Target {:?} must define at least one of `conversation_id` or `user_id`",
                self.label
            ));
        }
        if let Some(uid) = &self.user_id
            && !is_valid_numeric_id(uid)
        {
            return Err(anyhow!(
                "Target {:?} has invalid numeric user_id {:?}",
                self.label,
                uid
            ));
        }
        if let Some(cid) = &self.conversation_id
            && !is_valid_conversation_id(cid)
        {
            return Err(anyhow!(
                "Target {:?} has invalid conversation_id {:?}",
                self.label,
                cid
            ));
        }
        Ok(())
    }

    pub fn matches_exact(&self, query: &str) -> bool {
        let q = query.trim().trim_start_matches('@').to_lowercase();
        if q.is_empty() {
            return false;
        }
        self.label.to_lowercase() == q
            || self
                .user_id
                .as_deref()
                .map(|s| s.eq_ignore_ascii_case(&q))
                .unwrap_or(false)
            || self
                .conversation_id
                .as_deref()
                .map(|s| s.eq_ignore_ascii_case(&q))
                .unwrap_or(false)
    }

    pub fn matches_filter(&self, filter: &str) -> bool {
        let f = filter.trim().trim_start_matches('@').to_lowercase();
        if f.is_empty() {
            return false;
        }
        self.label.to_lowercase().contains(&f)
            || self
                .user_id
                .as_deref()
                .map(|s| s.eq_ignore_ascii_case(&f))
                .unwrap_or(false)
            || self
                .conversation_id
                .as_deref()
                .map(|s| s.eq_ignore_ascii_case(&f))
                .unwrap_or(false)
    }

    pub fn same_identity(&self, other: &Target) -> bool {
        if let (Some(a), Some(b)) = (&self.conversation_id, &other.conversation_id)
            && a == b
        {
            return true;
        }
        if let (Some(a), Some(b)) = (&self.user_id, &other.user_id)
            && a == b
        {
            return true;
        }
        false
    }
}

pub fn is_valid_numeric_id(raw: &str) -> bool {
    !raw.is_empty() && raw.len() <= 32 && raw.bytes().all(|b| b.is_ascii_digit())
}

pub fn is_valid_conversation_id(raw: &str) -> bool {
    !raw.is_empty()
        && raw.len() <= 80
        && raw.bytes().all(|b| b.is_ascii_digit() || b == b':')
        && raw.bytes().any(|b| b.is_ascii_digit())
        && !raw.starts_with(':')
        && !raw.ends_with(':')
}

impl Config {
    pub fn normalize(&mut self) {
        self.webhook_url = self.webhook_url.trim().to_string();
        self.schedule.normalize();
        for t in &mut self.targets {
            t.normalize();
        }
    }

    pub fn validate(&self) -> Result<()> {
        let has_valid_random =
            self.randomize && self.random_messages.iter().any(|m| !m.trim().is_empty());
        if self.randomize && self.random_messages.iter().any(|m| m.trim().is_empty()) {
            return Err(anyhow!(
                "`random_messages` contains an empty or whitespace-only entry"
            ));
        }
        if self.message.trim().is_empty() && !has_valid_random {
            return Err(anyhow!(
                "Config `message` cannot be empty unless `randomize = true` with non-empty `random_messages`"
            ));
        }
        self.schedule.validate()?;
        validate_webhook_url(&self.webhook_url)?;
        for target in &self.targets {
            target.validate()?;
        }
        Ok(())
    }
}

pub fn validate_webhook_url(raw: &str) -> Result<()> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Ok(());
    }
    let parsed = reqwest::Url::parse(trimmed)
        .with_context(|| "Invalid `webhook_url` in config.toml (malformed URL)")?;
    match parsed.scheme() {
        "https" => Ok(()),
        "http" => {
            if is_loopback_host(parsed.host_str()) {
                Ok(())
            } else {
                Err(anyhow!(
                    "Insecure `webhook_url`: only https:// (or http://localhost) is allowed"
                ))
            }
        }
        other => Err(anyhow!(
            "Unsupported `webhook_url` scheme {other:?}: only https:// is allowed"
        )),
    }
}

fn is_loopback_host(host: Option<&str>) -> bool {
    let Some(h) = host else {
        return false;
    };
    let unbracketed = h.trim_start_matches('[').trim_end_matches(']');
    unbracketed.eq_ignore_ascii_case("localhost")
        || unbracketed
            .parse::<Ipv4Addr>()
            .map(|ip| ip.is_loopback())
            .unwrap_or(false)
        || unbracketed
            .parse::<Ipv6Addr>()
            .map(|ip| ip.is_loopback())
            .unwrap_or(false)
}

pub fn is_discord_webhook(url_str: &str) -> bool {
    let Ok(parsed) = reqwest::Url::parse(url_str.trim()) else {
        return false;
    };
    let host_ok = match parsed.host_str() {
        Some(h) => {
            let lower = h.to_ascii_lowercase();
            lower == "discord.com"
                || lower.ends_with(".discord.com")
                || lower == "discordapp.com"
                || lower.ends_with(".discordapp.com")
        }
        None => false,
    };
    host_ok && parsed.path().starts_with("/api/webhooks/")
}

#[derive(Debug, Default, Serialize, Deserialize)]
pub struct State {
    #[serde(default)]
    pub sent: BTreeMap<String, SentRecord>,
    #[serde(default)]
    pub schedule_signature: Option<String>,
    #[serde(default)]
    pub installed_task_name: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SentRecord {
    pub label: String,
    pub date: String,
    pub time: String,
    pub message: String,
}

pub fn local_now_parts() -> (String, String) {
    let now = Local::now();
    (
        now.format("%Y-%m-%d").to_string(),
        now.format("%H:%M:%S").to_string(),
    )
}

pub fn local_today() -> String {
    Local::now().format("%Y-%m-%d").to_string()
}

pub fn local_time_now() -> String {
    Local::now().format("%H:%M:%S").to_string()
}

/// Converts a path to a clean absolute path without `\\?\` UNC prefixes and without trailing separators (except root).
pub fn normalize_dir_path(path: &Path) -> Result<PathBuf> {
    let abs = std::path::absolute(path)
        .with_context(|| format!("Failed to resolve path {}", path.display()))?;
    let s = abs.to_string_lossy();
    let trimmed = if s.len() > 3 && (s.ends_with('\\') || s.ends_with('/')) {
        s.trim_end_matches(['\\', '/'])
    } else {
        &s
    };
    Ok(PathBuf::from(trimmed))
}

pub fn resolve_base_dir(explicit: Option<&Path>) -> Result<PathBuf> {
    if let Some(dir) = explicit {
        return normalize_dir_path(dir);
    }
    let cwd = std::env::current_dir().context("Failed to get current directory")?;
    if cwd.join("config.toml").exists() {
        return normalize_dir_path(&cwd);
    }
    if let Ok(exe) = std::env::current_exe()
        && let Some(exe_dir) = exe.parent()
    {
        if exe_dir.join("config.toml").exists() {
            return normalize_dir_path(exe_dir);
        }
        if let Some(root) = exe_dir.parent().and_then(|p| p.parent())
            && root.join("config.toml").exists()
        {
            return normalize_dir_path(root);
        }
    }
    normalize_dir_path(&cwd)
}

pub fn load_config(path: &Path) -> Result<Config> {
    let raw = fs::read_to_string(path)
        .with_context(|| format!("Could not read config at {}", path.display()))?;
    let mut cfg: Config =
        toml::from_str(&raw).with_context(|| format!("Invalid TOML in {}", path.display()))?;
    cfg.normalize();
    cfg.validate()?;
    Ok(cfg)
}

pub fn load_or_default_config(path: &Path) -> Result<Config> {
    if !path.exists() {
        return Ok(Config::default());
    }
    load_config(path)
}

pub fn save_config(path: &Path, cfg: &Config) -> Result<()> {
    let mut normalized = cfg.clone();
    normalized.normalize();
    normalized.validate()?;
    let body = toml::to_string_pretty(&normalized)?;
    let content = format!(
        "# TikTok Streak Saver Configuration\n\
         # Edit directly or manage with: tiktok-streak add / remove / schedule\n\n\
         {body}"
    );
    atomic_write(path, content.as_bytes())
}

pub fn load_state(path: &Path) -> Result<State> {
    if !path.exists() {
        return Ok(State::default());
    }
    let raw = fs::read_to_string(path)
        .with_context(|| format!("Could not read state at {}", path.display()))?;
    serde_json::from_str(&raw).with_context(|| format!("Invalid JSON in {}", path.display()))
}

pub fn save_state(path: &Path, state: &State) -> Result<()> {
    let json = serde_json::to_string_pretty(state)?;
    atomic_write(path, format!("{json}\n").as_bytes())
}

fn atomic_write(path: &Path, bytes: &[u8]) -> Result<()> {
    let seq = TMP_COUNTER.fetch_add(1, Ordering::Relaxed);
    let tmp = path.with_extension(format!("tmp.{}.{seq}", std::process::id()));
    let write_res = (|| -> Result<()> {
        let mut f = File::create(&tmp)
            .with_context(|| format!("Failed creating temp file {}", tmp.display()))?;
        f.write_all(bytes)?;
        f.sync_all()?;
        Ok(())
    })();
    if let Err(err) = write_res {
        let _ = fs::remove_file(&tmp);
        return Err(err);
    }
    if let Err(err) = fs::rename(&tmp, path) {
        let _ = fs::remove_file(&tmp);
        return Err(err).with_context(|| format!("Failed replacing {}", path.display()));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn default_schedule_is_midnight_with_boot_catchup() {
        let mut cfg: Config = toml::from_str(
            r#"
            message = "🔥"
            [[targets]]
            label = "Test"
            user_id = "12345"
            "#,
        )
        .unwrap();
        cfg.normalize();
        assert!(cfg.schedule.enabled);
        assert_eq!(cfg.schedule.time, "00:00");
        assert!(cfg.schedule.run_on_boot);
        assert!(!cfg.schedule.wake_to_run);
        assert_eq!(cfg.schedule.task_name, "TikTokStreak");
        assert!(cfg.validate().is_ok());
    }

    #[test]
    fn rejects_bad_schedule_times_and_task_names() {
        for bad_time in ["24:00", "9:00", "12:60", "ab:cd", ""] {
            let s = ScheduleConfig {
                time: bad_time.into(),
                ..Default::default()
            };
            assert!(s.validate().is_err(), "expected error for {bad_time:?}");
        }
        for bad_name in ["", "a; calc.exe", "foo\\bar", "bad name", &"a".repeat(65)] {
            let s = ScheduleConfig {
                task_name: bad_name.into(),
                ..Default::default()
            };
            assert!(s.validate().is_err(), "expected error for {bad_name:?}");
        }
    }

    #[test]
    fn validates_target_ids_groups_and_random_messages() {
        let bad_cid = Target {
            label: "X".into(),
            user_id: None,
            conversation_id: Some(":::".into()),
            is_group: false,
            enabled: true,
        };
        assert!(bad_cid.validate().is_err());

        let bad_group = Target {
            label: "G".into(),
            user_id: Some("12345".into()),
            conversation_id: None,
            is_group: true,
            enabled: true,
        };
        assert!(bad_group.validate().is_err());

        let mut padded = Target {
            label: "  Alice  ".into(),
            user_id: Some(" 12345 ".into()),
            conversation_id: Some(" 0:1:1:12345 ".into()),
            is_group: false,
            enabled: true,
        };
        padded.normalize();
        assert_eq!(padded.label, "Alice");
        assert_eq!(padded.user_id.as_deref(), Some("12345"));
        assert_eq!(padded.conversation_id.as_deref(), Some("0:1:1:12345"));
        assert!(padded.validate().is_ok());

        let bad_rand = Config {
            randomize: true,
            random_messages: vec!["🔥".into(), "   ".into()],
            ..Default::default()
        };
        assert!(bad_rand.validate().is_err());
    }

    #[test]
    fn validates_webhook_urls_including_ipv6_loopback_and_discord_host() {
        assert!(validate_webhook_url("").is_ok());
        assert!(validate_webhook_url("https://discord.com/api/webhooks/1/abc").is_ok());
        assert!(validate_webhook_url("http://127.0.0.1:8080/hook").is_ok());
        assert!(validate_webhook_url("http://localhost:8080/hook").is_ok());
        assert!(validate_webhook_url("http://[::1]:8080/hook").is_ok());
        assert!(validate_webhook_url("http://example.com/hook").is_err());
        assert!(validate_webhook_url("file:///etc/passwd").is_err());

        assert!(is_discord_webhook(
            "https://discord.com/api/webhooks/123/tok"
        ));
        assert!(is_discord_webhook(
            "https://ptb.discord.com/api/webhooks/123/tok"
        ));
        assert!(is_discord_webhook(
            "https://discordapp.com/api/webhooks/123/tok"
        ));
        assert!(!is_discord_webhook(
            "https://evil.com/?q=discord.com/api/webhooks/1"
        ));
    }

    #[test]
    fn matches_filter_rejects_empty_and_at_only_queries() {
        let t = Target {
            label: "Sunny".into(),
            user_id: Some("999".into()),
            conversation_id: Some("0:1:1:999".into()),
            is_group: false,
            enabled: true,
        };
        assert!(!t.matches_filter(""));
        assert!(!t.matches_filter("   "));
        assert!(!t.matches_filter("@"));
        assert!(!t.matches_exact(""));
        assert!(t.matches_filter("sunny"));
        assert!(t.matches_exact("Sunny"));
        assert!(t.matches_exact("999"));
    }

    #[test]
    fn resolve_base_dir_absolutizes_relative_explicit_dir() {
        let p = resolve_base_dir(Some(Path::new("."))).unwrap();
        assert!(p.is_absolute());
    }

    #[test]
    fn config_and_state_atomic_roundtrip() {
        let dir = std::env::temp_dir().join(format!("ts_cfg_test_{}", std::process::id()));
        let _ = fs::create_dir_all(&dir);
        let cfg_path = dir.join("config.toml");
        let state_path = dir.join("state.json");

        let mut cfg = Config::default();
        cfg.targets.push(Target {
            label: "P GROUP".into(),
            user_id: None,
            conversation_id: Some("7530625830738657554".into()),
            is_group: true,
            enabled: true,
        });
        save_config(&cfg_path, &cfg).unwrap();
        let reloaded_cfg = load_config(&cfg_path).unwrap();
        assert_eq!(reloaded_cfg.targets.len(), 1);
        assert_eq!(reloaded_cfg.schedule.time, "00:00");

        let mut s = State::default();
        s.sent.insert(
            "cid:1".into(),
            SentRecord {
                label: "A".into(),
                date: "2026-12-30".into(),
                time: "00:00:05".into(),
                message: "🔥".into(),
            },
        );
        save_state(&state_path, &s).unwrap();
        s.schedule_signature = Some("sig1".into());
        save_state(&state_path, &s).unwrap();

        let loaded = load_state(&state_path).unwrap();
        assert_eq!(loaded.schedule_signature.as_deref(), Some("sig1"));
        assert_eq!(loaded.sent["cid:1"].message, "🔥");

        let _ = fs::remove_dir_all(&dir);
    }
}
