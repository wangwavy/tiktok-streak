use anyhow::{Context, Result, anyhow};
use chrono::{Datelike, Local, Weekday};
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use std::fs;
use std::io::Write;
use std::net::{Ipv4Addr, Ipv6Addr};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};

static TMP_COUNTER: AtomicU64 = AtomicU64::new(0);

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Config {
    #[serde(default = "default_message")]
    pub message: String,
    #[serde(default)]
    pub randomize: bool,
    #[serde(default)]
    pub random_messages: Vec<String>,
    #[serde(default)]
    pub schedule: ScheduleConfig,
    #[serde(default)]
    pub behavior: BehaviorConfig,
    #[serde(default)]
    pub notifications: NotificationConfig,
    #[serde(default)]
    pub targets: Vec<Target>,

    // Legacy top-level aliases migrated cleanly on normalize()
    #[serde(default, skip_serializing)]
    browser_path: Option<String>,
    #[serde(default, skip_serializing)]
    webhook_url: String,
    #[serde(default, skip_serializing)]
    notify_on_success: Option<bool>,
}

impl Default for Config {
    fn default() -> Self {
        Self {
            message: default_message(),
            randomize: false,
            random_messages: vec![default_message()],
            schedule: ScheduleConfig::default(),
            behavior: BehaviorConfig::default(),
            notifications: NotificationConfig::default(),
            targets: Vec::new(),
            browser_path: None,
            webhook_url: String::new(),
            notify_on_success: None,
        }
    }
}

fn default_message() -> String {
    "🔥".to_string()
}

fn default_true() -> bool {
    true
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct ScheduleConfig {
    #[serde(default = "default_true")]
    pub enabled: bool,
    /// Daily trigger time in 24-hour `HH:MM` format (defaults to `00:01` / 12:01 AM to avoid midnight OS timezone refreshes).
    #[serde(default = "default_schedule_time")]
    pub time: String,
    /// Also trigger shortly after logon/boot so missed runs execute on first boot.
    #[serde(default = "default_true")]
    pub run_on_boot: bool,
    /// Seconds to wait after Windows logon before running (lets Wi-Fi/Ethernet connect).
    #[serde(default = "default_boot_delay_secs")]
    pub boot_delay_secs: u16,
    /// Number of Task Scheduler retries if a scheduled run fails (e.g. offline on wake).
    #[serde(default = "default_retry_count")]
    pub retry_count: u8,
    /// Minutes between Task Scheduler failure retries.
    #[serde(default = "default_retry_interval_mins")]
    pub retry_interval_mins: u8,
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
            boot_delay_secs: default_boot_delay_secs(),
            retry_count: default_retry_count(),
            retry_interval_mins: default_retry_interval_mins(),
            wake_to_run: false,
            task_name: default_task_name(),
        }
    }
}

fn default_schedule_time() -> String {
    "00:01".to_string()
}
fn default_boot_delay_secs() -> u16 {
    45
}
fn default_retry_count() -> u8 {
    3
}
fn default_retry_interval_mins() -> u8 {
    2
}
fn default_task_name() -> String {
    "TikTokStreak".to_string()
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct BehaviorConfig {
    #[serde(default = "default_true")]
    pub headless: bool,
    #[serde(default = "default_true")]
    pub block_media: bool,
    #[serde(default = "default_true")]
    pub verify_delivery: bool,
    /// Per-target minimum settle window (ms) before verifying bubbles for red (!) failures.
    #[serde(default = "default_settle_ms")]
    pub settle_ms: u64,
    /// Inter-target pacing gap (ms) inside the pipelined batch.
    #[serde(default = "default_pacing_ms")]
    pub pacing_ms: u64,
    /// Max dispatch attempts per target on transient failure.
    #[serde(default = "default_max_retries")]
    pub max_retries: u8,
    /// Global run timeout in seconds.
    #[serde(default = "default_run_timeout_secs")]
    pub run_timeout_secs: u64,
    /// Optional explicit Chrome/Edge/Brave binary path.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub browser_path: Option<String>,
}

impl Default for BehaviorConfig {
    fn default() -> Self {
        Self {
            headless: true,
            block_media: true,
            verify_delivery: true,
            settle_ms: default_settle_ms(),
            pacing_ms: default_pacing_ms(),
            max_retries: default_max_retries(),
            run_timeout_secs: default_run_timeout_secs(),
            browser_path: None,
        }
    }
}

fn default_settle_ms() -> u64 {
    1000
}
fn default_pacing_ms() -> u64 {
    0
}
fn default_max_retries() -> u8 {
    2
}
fn default_run_timeout_secs() -> u64 {
    180
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct NotificationConfig {
    #[serde(default)]
    pub webhook_url: String,
    #[serde(default)]
    pub notify_on_success: bool,
    #[serde(default = "default_true")]
    pub notify_on_failure: bool,
    /// Optional mention prefix on failure alerts (e.g. Discord `<@123456789>` or `<@&role_id>`).
    #[serde(default)]
    pub mention: String,
}

impl Default for NotificationConfig {
    fn default() -> Self {
        Self {
            webhook_url: String::new(),
            notify_on_success: false,
            notify_on_failure: true,
            mention: String::new(),
        }
    }
}

pub fn validate_task_name(name: &str) -> Result<()> {
    if name.is_empty()
        || name.len() > 64
        || !name
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_')
    {
        return Err(anyhow!(
            "Invalid task name {name:?}: must be 1-64 ASCII letters, digits, '-' or '_'"
        ));
    }
    Ok(())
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
        validate_task_name(&self.task_name)?;
        if self.boot_delay_secs > 600 {
            return Err(anyhow!("schedule.boot_delay_secs must be 0-600"));
        }
        if self.retry_count > 10 {
            return Err(anyhow!("schedule.retry_count must be 0-10"));
        }
        if self.retry_interval_mins == 0 || self.retry_interval_mins > 60 {
            return Err(anyhow!("schedule.retry_interval_mins must be 1-60"));
        }
        Ok(())
    }

    pub fn signature(&self, exe_path: &Path, base_dir: &Path, run_timeout_secs: u64) -> String {
        format!(
            "v7|{}|{}|{}|{}|{}|{}|{}|{}|{}|{}",
            self.task_name,
            self.time,
            self.run_on_boot,
            self.boot_delay_secs,
            self.retry_count,
            self.retry_interval_mins,
            self.wake_to_run,
            run_timeout_secs,
            exe_path.display(),
            base_dir.display()
        )
    }
}

impl BehaviorConfig {
    pub fn validate(&self) -> Result<()> {
        if self.settle_ms < 250 || self.settle_ms > 15_000 {
            return Err(anyhow!("behavior.settle_ms must be 250-15000"));
        }
        if self.pacing_ms > 5_000 {
            return Err(anyhow!("behavior.pacing_ms must be 0-5000"));
        }
        if self.max_retries == 0 || self.max_retries > 5 {
            return Err(anyhow!("behavior.max_retries must be 1-5"));
        }
        if self.run_timeout_secs < 30 || self.run_timeout_secs > 900 {
            return Err(anyhow!("behavior.run_timeout_secs must be 30-900"));
        }
        Ok(())
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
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
    /// Optional per-target message override (falls back to global `message` / `random_messages`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub message: Option<String>,
    /// Optional weekday filter (`mon`, `tue`, `wed`, `thu`, `fri`, `sat`, `sun`). Empty = every day.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub days: Vec<String>,
    /// Lower numbers run first (default 0).
    #[serde(default, skip_serializing_if = "is_zero")]
    pub priority: i32,
}

fn is_false(v: &bool) -> bool {
    !*v
}
fn is_true(v: &bool) -> bool {
    *v
}
fn is_zero(v: &i32) -> bool {
    *v == 0
}

pub fn parse_and_validate_days(raw: &str) -> Result<Vec<String>> {
    let mut out = Vec::new();
    for part in raw.split(',') {
        let d = part.trim().to_ascii_lowercase();
        if d.is_empty() {
            continue;
        }
        if !matches!(
            d.as_str(),
            "mon" | "tue" | "wed" | "thu" | "fri" | "sat" | "sun"
        ) {
            return Err(anyhow!(
                "Invalid weekday {d:?}: expected mon, tue, wed, thu, fri, sat, or sun"
            ));
        }
        if !out.contains(&d) {
            out.push(d);
        }
    }
    Ok(out)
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
        self.message = self
            .message
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_string);
        self.days = self
            .days
            .iter()
            .map(|d| d.trim().to_ascii_lowercase())
            .filter(|d| !d.is_empty())
            .collect();
    }

    pub fn is_scheduled_for_weekday(&self, day: Weekday) -> bool {
        if self.days.is_empty() {
            return true;
        }
        let code = match day {
            Weekday::Mon => "mon",
            Weekday::Tue => "tue",
            Weekday::Wed => "wed",
            Weekday::Thu => "thu",
            Weekday::Fri => "fri",
            Weekday::Sat => "sat",
            Weekday::Sun => "sun",
        };
        self.days.iter().any(|d| d == code)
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
        for d in &self.days {
            if !matches!(
                d.as_str(),
                "mon" | "tue" | "wed" | "thu" | "fri" | "sat" | "sun"
            ) {
                return Err(anyhow!(
                    "Target {:?} has invalid weekday {:?}: expected mon/tue/wed/thu/fri/sat/sun",
                    self.label,
                    d
                ));
            }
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
        if self.behavior.browser_path.is_none()
            && let Some(bp) = self.browser_path.take()
            && !bp.trim().is_empty()
        {
            self.behavior.browser_path = Some(bp);
        }
        if self.notifications.webhook_url.trim().is_empty() && !self.webhook_url.trim().is_empty() {
            self.notifications.webhook_url = std::mem::take(&mut self.webhook_url);
        }
        if let Some(nos) = self.notify_on_success.take()
            && !self.notifications.notify_on_success
        {
            self.notifications.notify_on_success = nos;
        }

        self.notifications.webhook_url = self.notifications.webhook_url.trim().to_string();
        self.notifications.mention = self.notifications.mention.trim().to_string();
        self.behavior.browser_path = self
            .behavior
            .browser_path
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_string);
        self.schedule.normalize();
        for t in &mut self.targets {
            t.normalize();
        }
    }

    pub fn validate(&self) -> Result<()> {
        if self.randomize {
            if self.random_messages.is_empty() {
                return Err(anyhow!(
                    "`randomize = true` requires at least one entry in `random_messages`"
                ));
            }
            if self.random_messages.iter().any(|m| m.trim().is_empty()) {
                return Err(anyhow!(
                    "`random_messages` contains an empty or whitespace-only entry"
                ));
            }
        }
        if self.message.trim().is_empty() && !self.randomize {
            return Err(anyhow!(
                "Config `message` cannot be empty unless `randomize = true` with non-empty `random_messages`"
            ));
        }
        self.schedule.validate()?;
        self.behavior.validate()?;
        validate_webhook_url(&self.notifications.webhook_url)?;
        for (i, target) in self.targets.iter().enumerate() {
            target.validate()?;
            for prev in &self.targets[..i] {
                if target.same_identity(prev) {
                    return Err(anyhow!(
                        "Duplicate target identity detected between {:?} and {:?}",
                        prev.label,
                        target.label
                    ));
                }
            }
        }
        Ok(())
    }

    /// Dynamic dotted-key setter used by `tiktok-streak config set <key> <value>`.
    /// Mutates transactionally (leaves `self` unchanged on validation failure).
    /// Returns `true` if a task-affecting setting (`schedule.*` or `behavior.run_timeout_secs`) changed.
    pub fn set_key(&mut self, key: &str, value: &str) -> Result<bool> {
        let mut next = self.clone();
        let k = key.trim().to_ascii_lowercase();
        let v = value.trim();
        let mut schedule_changed = false;
        match k.as_str() {
            "message" => next.message = value.to_string(),
            "randomize" => next.randomize = parse_bool(v, &k)?,
            "random_messages" => {
                next.random_messages = v
                    .split('|')
                    .map(|s| s.trim().to_string())
                    .filter(|s| !s.is_empty())
                    .collect();
            }
            "schedule.enabled" => {
                next.schedule.enabled = parse_bool(v, &k)?;
                schedule_changed = true;
            }
            "schedule.time" => {
                next.schedule.time = v.to_string();
                schedule_changed = true;
            }
            "schedule.run_on_boot" => {
                next.schedule.run_on_boot = parse_bool(v, &k)?;
                schedule_changed = true;
            }
            "schedule.boot_delay_secs" => {
                next.schedule.boot_delay_secs = parse_num(v, &k)?;
                schedule_changed = true;
            }
            "schedule.retry_count" => {
                next.schedule.retry_count = parse_num(v, &k)?;
                schedule_changed = true;
            }
            "schedule.retry_interval_mins" => {
                next.schedule.retry_interval_mins = parse_num(v, &k)?;
                schedule_changed = true;
            }
            "schedule.wake_to_run" => {
                next.schedule.wake_to_run = parse_bool(v, &k)?;
                schedule_changed = true;
            }
            "schedule.task_name" => {
                next.schedule.task_name = v.to_string();
                schedule_changed = true;
            }
            "behavior.headless" => next.behavior.headless = parse_bool(v, &k)?,
            "behavior.block_media" => next.behavior.block_media = parse_bool(v, &k)?,
            "behavior.verify_delivery" => next.behavior.verify_delivery = parse_bool(v, &k)?,
            "behavior.settle_ms" => next.behavior.settle_ms = parse_num(v, &k)?,
            "behavior.pacing_ms" => next.behavior.pacing_ms = parse_num(v, &k)?,
            "behavior.max_retries" => next.behavior.max_retries = parse_num(v, &k)?,
            "behavior.run_timeout_secs" => {
                next.behavior.run_timeout_secs = parse_num(v, &k)?;
                schedule_changed = true;
            }
            "behavior.browser_path" | "browser_path" => {
                next.behavior.browser_path = if v.is_empty() || v.eq_ignore_ascii_case("auto") {
                    None
                } else {
                    Some(v.to_string())
                };
            }
            "notifications.webhook_url" | "webhook_url" => {
                next.notifications.webhook_url = v.to_string();
            }
            "notifications.notify_on_success" | "notify_on_success" => {
                next.notifications.notify_on_success = parse_bool(v, &k)?;
            }
            "notifications.notify_on_failure" => {
                next.notifications.notify_on_failure = parse_bool(v, &k)?;
            }
            "notifications.mention" => {
                next.notifications.mention = v.to_string();
            }
            _ => {
                return Err(anyhow!(
                    "Unknown config key {key:?}. Supported keys: message, randomize, random_messages (pipe-separated), \
                     schedule.{{enabled,time,run_on_boot,boot_delay_secs,retry_count,retry_interval_mins,wake_to_run,task_name}}, \
                     behavior.{{headless,block_media,verify_delivery,settle_ms,pacing_ms,max_retries,run_timeout_secs,browser_path}}, \
                     notifications.{{webhook_url,notify_on_success,notify_on_failure,mention}}"
                ));
            }
        }
        next.normalize();
        next.validate()?;
        *self = next;
        Ok(schedule_changed)
    }
}

fn parse_bool(v: &str, key: &str) -> Result<bool> {
    match v.to_ascii_lowercase().as_str() {
        "true" | "1" | "yes" | "on" => Ok(true),
        "false" | "0" | "no" | "off" => Ok(false),
        _ => Err(anyhow!("Invalid boolean for {key}: {v:?} (use true/false)")),
    }
}

fn parse_num<T: std::str::FromStr>(v: &str, key: &str) -> Result<T> {
    v.parse::<T>()
        .map_err(|_| anyhow!("Invalid number for {key}: {v:?}"))
}

pub fn redact_webhook_url(raw: &str) -> String {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return "(none)".to_string();
    }
    if let Ok(parsed) = reqwest::Url::parse(trimmed) {
        let host = parsed.host_str().unwrap_or("unknown");
        return format!("{}://{host}/***", parsed.scheme());
    }
    "(configured)".to_string()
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

pub fn is_slack_webhook(url_str: &str) -> bool {
    let Ok(parsed) = reqwest::Url::parse(url_str.trim()) else {
        return false;
    };
    parsed
        .host_str()
        .map(|h| h.eq_ignore_ascii_case("hooks.slack.com"))
        .unwrap_or(false)
        && parsed.path().starts_with("/services/")
}

/// Extracts explicit Discord user/role IDs from a configured `notifications.mention` string
/// (e.g. `<@123456>` -> user ID `"123456"`, `<@&98765>` -> role ID `"98765"`).
pub fn parse_discord_allowed_mentions(mention: &str) -> (Vec<String>, Vec<String>) {
    let mut users = Vec::new();
    let mut roles = Vec::new();
    let mut rest = mention;
    while let Some(start) = rest.find("<@") {
        let after = &rest[start + 2..];
        let Some(end) = after.find('>') else {
            break;
        };
        let token = &after[..end];
        if let Some(role_id) = token.strip_prefix('&') {
            if is_valid_numeric_id(role_id) {
                roles.push(role_id.to_string());
            }
        } else {
            let user_id = token.strip_prefix('!').unwrap_or(token);
            if is_valid_numeric_id(user_id) {
                users.push(user_id.to_string());
            }
        }
        rest = &after[end + 1..];
    }
    (users, roles)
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
    /// `false` while a message was sent but its delivery is not confirmed yet.
    #[serde(default = "default_true", skip_serializing_if = "is_true")]
    pub confirmed: bool,
    /// IDs of the last messages in the chat right before an unconfirmed send.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub anchors: Vec<String>,
}

#[derive(Debug, Clone)]
pub struct LocalClockSnapshot {
    pub date: String,
    pub time: String,
    pub weekday: Weekday,
    pub ordinal: usize,
}

pub fn local_snapshot() -> LocalClockSnapshot {
    let now = Local::now();
    LocalClockSnapshot {
        date: now.format("%Y-%m-%d").to_string(),
        time: now.format("%H:%M:%S").to_string(),
        weekday: now.weekday(),
        ordinal: now.ordinal() as usize,
    }
}

pub fn local_now_parts() -> (String, String) {
    let snap = local_snapshot();
    (snap.date, snap.time)
}

pub fn local_time_now() -> String {
    Local::now().format("%H:%M:%S").to_string()
}

/// Converts a path to a clean absolute path without trailing separators (except root).
pub fn normalize_dir_path(path: &Path) -> Result<PathBuf> {
    let abs = std::path::absolute(path)
        .with_context(|| format!("Failed to resolve path {}", path.display()))?;
    let s = abs.to_string_lossy();
    let min_root_len = if cfg!(windows) { 3 } else { 1 };
    let trimmed = if s.len() > min_root_len && (s.ends_with('\\') || s.ends_with('/')) {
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
        "# TikTokStreak Configuration\n\
         # Edit directly or run: tiktok-streak config set <key> <value> | add | remove | enable | disable\n\n\
         {body}"
    );
    atomic_write(path, content.as_bytes())
}

/// Saves a config the user edited by hand exactly as written, with their comments.
pub fn save_config_text(path: &Path, text: &[u8]) -> Result<()> {
    atomic_write(path, text)
}

pub fn load_state(path: &Path) -> Result<State> {
    if !path.exists() {
        return Ok(State::default());
    }
    let raw = fs::read_to_string(path)
        .with_context(|| format!("Could not read state at {}", path.display()))?;
    let mut state: State = serde_json::from_str(&raw)
        .with_context(|| format!("Invalid JSON in {}", path.display()))?;
    // Sanitize untrusted/corrupt installed_task_name from state.json
    if let Some(name) = state.installed_task_name.as_deref()
        && validate_task_name(name).is_err()
    {
        state.installed_task_name = None;
    }
    Ok(state)
}

pub fn save_state(path: &Path, state: &State) -> Result<()> {
    let json = serde_json::to_string_pretty(state)?;
    atomic_write(path, format!("{json}\n").as_bytes())
}

fn atomic_write(path: &Path, bytes: &[u8]) -> Result<()> {
    let seq = TMP_COUNTER.fetch_add(1, Ordering::Relaxed);
    let tmp = path.with_extension(format!("tmp.{}.{seq}", std::process::id()));
    let write_res = (|| -> Result<()> {
        // A killed run with the same process ID may have left this file behind
        let _ = fs::remove_file(&tmp);
        let mut opts = fs::OpenOptions::new();
        opts.write(true).create_new(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            opts.mode(0o600);
        }
        let mut f = opts
            .open(&tmp)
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
    fn default_schedule_and_legacy_migration_work() {
        let mut cfg: Config = toml::from_str(
            r#"
            message = "🔥"
            browser_path = "C:\\chrome.exe"
            webhook_url = "https://discord.com/api/webhooks/1/secret"
            notify_on_success = true
            [[targets]]
            label = "Test"
            user_id = "12345"
            "#,
        )
        .unwrap();
        cfg.normalize();
        assert!(cfg.schedule.enabled);
        assert_eq!(cfg.schedule.time, "00:01");
        assert!(cfg.schedule.run_on_boot);
        assert_eq!(cfg.behavior.browser_path.as_deref(), Some("C:\\chrome.exe"));
        assert_eq!(
            cfg.notifications.webhook_url,
            "https://discord.com/api/webhooks/1/secret"
        );
        assert!(cfg.notifications.notify_on_success);
        assert!(cfg.validate().is_ok());
    }

    #[test]
    fn denies_unknown_toml_keys_and_duplicate_target_identities() {
        let typo_toml = r#"
            message = "🔥"
            [behavior]
            verify_delivry = false
        "#;
        assert!(toml::from_str::<Config>(typo_toml).is_err());

        let mut dup = Config::default();
        dup.targets.push(Target {
            label: "A".into(),
            user_id: Some("123".into()),
            conversation_id: Some("0:1:1:123".into()),
            is_group: false,
            enabled: true,
            message: None,
            days: vec![],
            priority: 0,
        });
        dup.targets.push(Target {
            label: "B".into(),
            user_id: Some("123".into()),
            conversation_id: None,
            is_group: false,
            enabled: true,
            message: None,
            days: vec![],
            priority: 0,
        });
        assert!(dup.validate().is_err());

        let empty_rand = Config {
            randomize: true,
            random_messages: Vec::new(),
            ..Default::default()
        };
        assert!(empty_rand.validate().is_err());
    }

    #[test]
    fn set_key_covers_all_sections_and_reports_schedule_changes() {
        let mut cfg = Config::default();
        assert!(cfg.set_key("schedule.time", "08:30").unwrap());
        assert!(cfg.set_key("schedule.enabled", "false").unwrap());
        assert!(cfg.set_key("schedule.boot_delay_secs", "60").unwrap());
        assert!(cfg.set_key("schedule.retry_count", "5").unwrap());
        assert!(cfg.set_key("schedule.retry_interval_mins", "5").unwrap());
        assert!(cfg.set_key("behavior.run_timeout_secs", "300").unwrap());
        assert!(!cfg.set_key("behavior.pacing_ms", "0").unwrap());
        assert!(!cfg.set_key("behavior.max_retries", "3").unwrap());
        assert!(!cfg.set_key("behavior.browser_path", "auto").unwrap());
        assert!(cfg.behavior.browser_path.is_none());
        assert!(
            !cfg.set_key(
                "notifications.webhook_url",
                "https://hooks.slack.com/services/T/B/X"
            )
            .unwrap()
        );
        assert!(
            !cfg.set_key("notifications.notify_on_failure", "false")
                .unwrap()
        );
        assert!(!cfg.set_key("notifications.mention", "<@123456>").unwrap());
        assert!(!cfg.set_key("random_messages", "🔥 | yo | hey").unwrap());
        assert_eq!(cfg.random_messages, vec!["🔥", "yo", "hey"]);

        assert!(cfg.set_key("schedule.time", "25:00").is_err());
        assert_eq!(cfg.schedule.time, "08:30");
        assert!(cfg.set_key("behavior.settle_ms", "10").is_err());
        assert_eq!(cfg.behavior.settle_ms, 1000);
        assert!(cfg.set_key("unknown.key", "1").is_err());
        assert!(cfg.validate().is_ok());
    }

    #[test]
    fn validates_webhooks_slack_and_discord_allowed_mentions() {
        assert!(validate_webhook_url("").is_ok());
        assert!(validate_webhook_url("https://discord.com/api/webhooks/1/abc").is_ok());
        assert!(validate_webhook_url("http://127.0.0.1:8080/hook").is_ok());
        assert!(validate_webhook_url("http://[::1]:8080/hook").is_ok());
        assert!(validate_webhook_url("http://example.com/hook").is_err());
        assert!(validate_webhook_url("file:///etc/passwd").is_err());

        assert_eq!(
            redact_webhook_url("https://discord.com/api/webhooks/123/supersecret"),
            "https://discord.com/***"
        );
        assert_eq!(
            redact_webhook_url("https://user:pass@hooks.example.com/v1/secret"),
            "https://hooks.example.com/***"
        );
        assert_eq!(redact_webhook_url(""), "(none)");
        assert_eq!(redact_webhook_url("not-a-url"), "(configured)");

        assert!(is_discord_webhook(
            "https://discord.com/api/webhooks/123/tok"
        ));
        assert!(is_discord_webhook(
            "https://ptb.discord.com/api/webhooks/123/tok"
        ));
        assert!(!is_discord_webhook(
            "https://evil.com/?q=discord.com/api/webhooks/1"
        ));
        assert!(is_slack_webhook(
            "https://hooks.slack.com/services/T00/B00/XXX"
        ));
        assert!(!is_slack_webhook("https://evil.com/services/T00/B00/XXX"));

        let (users, roles) =
            parse_discord_allowed_mentions("<@12345> <@!67890> <@&55555> @everyone");
        assert_eq!(users, vec!["12345", "67890"]);
        assert_eq!(roles, vec!["55555"]);
    }

    #[test]
    fn load_state_sanitizes_malicious_installed_task_name() {
        let dir = std::env::temp_dir().join(format!("ts_state_san_{}", std::process::id()));
        let _ = fs::create_dir_all(&dir);
        let p = dir.join("state.json");
        fs::write(&p, r#"{"sent":{},"installed_task_name":"*"}"#).unwrap();
        let s = load_state(&p).unwrap();
        assert!(s.installed_task_name.is_none());
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn weekday_filter_and_validation() {
        let mut t = Target {
            label: "Work".into(),
            user_id: Some("123".into()),
            conversation_id: None,
            is_group: false,
            enabled: true,
            message: Some("  hi  ".into()),
            days: parse_and_validate_days("MON, fri, mon").unwrap(),
            priority: -1,
        };
        t.normalize();
        assert_eq!(t.days, vec!["mon", "fri"]);
        assert!(t.is_scheduled_for_weekday(Weekday::Mon));
        assert!(!t.is_scheduled_for_weekday(Weekday::Sun));
        assert!(parse_and_validate_days("funday").is_err());
    }

    #[test]
    fn config_example_toml_parses_and_round_trips_atomically() {
        let raw = include_str!("../config.example.toml");
        let mut cfg: Config = toml::from_str(raw).expect("config.example.toml must parse");
        cfg.normalize();
        cfg.validate().expect("config.example.toml must validate");
        assert_eq!(cfg.targets.len(), 2);

        let dir = std::env::temp_dir().join(format!("ts_cfg_rt_{}", std::process::id()));
        let _ = fs::create_dir_all(&dir);
        let p = dir.join("config.toml");
        save_config(&p, &cfg).unwrap();
        let reloaded = load_config(&p).unwrap();
        assert_eq!(reloaded.message, cfg.message);
        assert_eq!(reloaded.schedule, cfg.schedule);
        assert_eq!(reloaded.behavior, cfg.behavior);
        assert_eq!(reloaded.targets.len(), cfg.targets.len());
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn leftover_temp_file_of_a_killed_run_does_not_block_saving() {
        let dir = std::env::temp_dir().join(format!("tts_tmp_{}", std::process::id()));
        fs::create_dir_all(&dir).unwrap();
        let path = dir.join("state.json");
        // Process IDs get reused, always so in a container
        let next = TMP_COUNTER.load(Ordering::Relaxed);
        for seq in next..next + 50 {
            let tmp = path.with_extension(format!("tmp.{}.{seq}", std::process::id()));
            fs::write(tmp, "{").unwrap();
        }
        save_state(&path, &State::default()).unwrap();
        assert!(load_state(&path).is_ok());
        let _ = fs::remove_dir_all(&dir);
    }
}
