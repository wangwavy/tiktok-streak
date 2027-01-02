use anyhow::{Context, Result, anyhow};
use jiff::ZonedDateTime;
use jiff::civil::{Date, Weekday};
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use std::fs;
use std::io::Write;
use std::net::{Ipv4Addr, Ipv6Addr};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use toml_edit::{ArrayOfTables, DocumentMut, Item, Table, Value};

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
    // An empty list as `targets = []` would clash with a `[[targets]]` that is added by hand
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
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
    /// Seconds to wait after logon/boot before running (lets Wi-Fi/Ethernet connect).
    #[serde(default = "default_boot_delay_secs")]
    pub boot_delay_secs: u16,
    /// Number of immediate retries if a scheduled run fails (e.g. offline on wake).
    #[serde(default = "default_retry_count")]
    pub retry_count: u8,
    /// Minutes between immediate failure retries.
    #[serde(default = "default_retry_interval_mins")]
    pub retry_interval_mins: u8,
    /// Optional: wake sleeping PC to run at scheduled time (Windows).
    #[serde(default)]
    pub wake_to_run: bool,
    /// Scheduled task/unit/agent name.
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
        if parts.len() != 2
            || !parts
                .iter()
                .all(|p| p.len() == 2 && p.bytes().all(|b| b.is_ascii_digit()))
        {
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
            "v11|{}|{}|{}|{}|{}|{}|{}|{}|{}|{}",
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

    /// Extracts the executable path stored in a `signature()` string, even if the path contains `|`.
    pub fn signature_exe<'a>(installed: &'a str, base_dir: &Path) -> Option<&'a Path> {
        let suffix = format!("|{}", base_dir.display());
        let without_dir = installed.strip_suffix(&suffix)?;
        // Skip the 9 fixed pipe-delimited header fields: v11 + 8 settings.
        let mut rest = without_dir;
        for _ in 0..9 {
            let idx = rest.find('|')?;
            rest = &rest[idx + 1..];
        }
        (!rest.is_empty()).then(|| Path::new(rest))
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
    /// The @handle, if the label doesn't have it. Only the chat with this handle gets the message.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub handle: Option<String>,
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
        // Only the ID of a chat between two people has colons
        if let Some(cid) = &self.conversation_id {
            self.is_group = !cid.contains(':');
        }
        self.handle = self
            .handle
            .as_deref()
            .map(|h| h.trim().trim_start_matches('@'))
            .filter(|h| !h.is_empty())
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
            Weekday::Monday => "mon",
            Weekday::Tuesday => "tue",
            Weekday::Wednesday => "wed",
            Weekday::Thursday => "thu",
            Weekday::Friday => "fri",
            Weekday::Saturday => "sat",
            Weekday::Sunday => "sun",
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

    /// The handle, or the one in a label such as `Anna (@anna)`, which is what `add` writes, or
    /// `@anna`.
    pub fn handle(&self) -> Option<&str> {
        let label = self.label.trim();
        self.handle.as_deref().or_else(|| {
            label
                .strip_suffix(')')
                .and_then(|l| l.rsplit_once("(@"))
                .map(|(_, handle)| handle)
                .or_else(|| label.strip_prefix('@'))
                .filter(|h| !h.is_empty())
        })
    }

    /// What stays the same when a friend changes the handle.
    pub fn id(&self) -> Option<&str> {
        self.user_id.as_deref().or(self.conversation_id.as_deref())
    }

    /// Sets the handle. It is only written when the label doesn't say it already.
    pub fn set_handle(&mut self, handle: &str) {
        self.handle = None;
        if self
            .handle()
            .is_none_or(|known| !known.eq_ignore_ascii_case(handle))
        {
            self.handle = Some(handle.to_string());
        }
    }

    /// Whether `filter` is a part of the label, or one of the IDs.
    pub fn matches_filter(&self, filter: &str) -> bool {
        let f = filter.trim().to_lowercase();
        !f.is_empty() && (self.label.to_lowercase().contains(&f) || self.has_id(&f))
    }

    fn has_id(&self, id: &str) -> bool {
        self.user_id.as_deref() == Some(id) || self.conversation_id.as_deref() == Some(id)
    }

    pub fn same_identity(&self, other: &Target) -> bool {
        if let (Some(a), Some(b)) = (&self.conversation_id, &other.conversation_id) {
            return a == b;
        }
        if let (Some(a), Some(b)) = (&self.user_id, &other.user_id)
            && a == b
        {
            return true;
        }
        // One has the friend's ID and the other the chat, whose ID holds the IDs of both people
        let is_chat_of = |cid: &Option<String>, uid: &Option<String>| matches!((cid, uid), (Some(cid), Some(uid)) if cid.split(':').skip(2).any(|id| id == uid));
        (self.user_id.is_none() && is_chat_of(&self.conversation_id, &other.user_id))
            || (other.user_id.is_none() && is_chat_of(&other.conversation_id, &self.user_id))
    }
}

/// Indices of the targets that `query` names in full. `@anna` means the friend with that handle, and
/// only without one a label `anna`. A query without the `@` looks at labels and IDs first.
pub fn find_exact(targets: &[Target], query: &str) -> Vec<usize> {
    let q = query.trim();
    let name = q.trim_start_matches('@').to_lowercase();
    let find = |is_match: &dyn Fn(&Target) -> bool| -> Vec<usize> {
        (0..targets.len())
            .filter(|&i| !name.is_empty() && is_match(&targets[i]))
            .collect()
    };
    let by_handle = find(&|t| t.handle().is_some_and(|h| h.to_lowercase() == name));
    let by_label = find(&|t| t.label.to_lowercase() == name || t.has_id(&name));
    let (first, second) = if q.starts_with('@') {
        (by_handle, by_label)
    } else {
        (by_label, by_handle)
    };
    if first.is_empty() { second } else { first }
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
                        "{:?} and {:?} are the same chat, so the message would be sent twice. Remove one of the two",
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
            if is_valid_numeric_id(role_id) && !roles.iter().any(|r| r == role_id) {
                roles.push(role_id.to_string());
            }
        } else {
            let user_id = token.strip_prefix('!').unwrap_or(token);
            if is_valid_numeric_id(user_id) && !users.iter().any(|u| u == user_id) {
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
    /// Handles that TikTok itself gave for an ID, because people can change theirs, and titles of groups
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub handles: BTreeMap<String, String>,
}

impl State {
    /// A target's key changes when its `conversation_id` gets known or is dropped. Without this,
    /// today's record would be lost and the friend would get the message twice.
    pub fn follow_changed_keys(&mut self, targets: &[Target]) {
        for target in targets {
            let Some(uid) = target.user_id.as_deref().filter(|_| !target.is_group) else {
                continue;
            };
            let key = target.state_key();
            let times = |k: &str| {
                k.strip_prefix("cid:")
                    .map_or(0, |c| c.split(':').skip(2).filter(|id| *id == uid).count())
            };
            // Your own ID is in the key of every friend, so for a chat with yourself those don't count
            let in_keys = self.sent.keys().filter(|k| times(k) > 0).count();
            let wanted = if times(&key) > 1 || in_keys > 1 { 2 } else { 1 };
            let is_old_key = |k: &str| {
                k != key
                    && (k.strip_prefix("uid:") == Some(uid)
                        || (k.starts_with("cid:") && times(k) >= wanted))
                    && !targets.iter().any(|t| t.state_key() == k)
            };
            let old: Vec<String> = self
                .sent
                .keys()
                .filter(|k| is_old_key(k))
                .cloned()
                .collect();
            for k in old {
                if let Some(rec) = self.sent.remove(&k)
                    && self.sent.get(&key).is_none_or(|now| now.date < rec.date)
                {
                    self.sent.insert(key.clone(), rec);
                }
            }
        }
    }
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

impl SentRecord {
    /// Whether this is the message for `today`. Tomorrow's date counts too: the clock was ahead when
    /// it was sent, or the computer has moved to a time zone further west since.
    pub fn is_for(&self, today: &str) -> bool {
        let day = |date: &str| date.parse::<Date>();
        self.date == today
            || matches!((day(&self.date), day(today)), (Ok(sent), Ok(today)) if today.tomorrow().ok() == Some(sent))
    }
}

pub fn weekday_short(day: Weekday) -> &'static str {
    match day {
        Weekday::Monday => "Mon",
        Weekday::Tuesday => "Tue",
        Weekday::Wednesday => "Wed",
        Weekday::Thursday => "Thu",
        Weekday::Friday => "Fri",
        Weekday::Saturday => "Sat",
        Weekday::Sunday => "Sun",
    }
}

#[derive(Debug, Clone)]
pub struct LocalClockSnapshot {
    pub date: String,
    pub time: String,
    pub weekday: Weekday,
    pub ordinal: usize,
}

pub fn local_snapshot() -> LocalClockSnapshot {
    let now = ZonedDateTime::now();
    LocalClockSnapshot {
        date: now.date().to_string(),
        time: format!("{:02}:{:02}:{:02}", now.hour(), now.minute(), now.second()),
        weekday: now.weekday(),
        ordinal: now.day_of_year() as usize,
    }
}

pub fn local_now_parts() -> (String, String) {
    let snap = local_snapshot();
    (snap.date, snap.time)
}

pub fn local_time_now() -> String {
    let now = ZonedDateTime::now();
    format!("{:02}:{:02}:{:02}", now.hour(), now.minute(), now.second())
}

/// Converts a path to a clean absolute path without trailing separators (except root).
pub fn normalize_dir_path(path: &Path) -> Result<PathBuf> {
    let abs = std::path::absolute(path)
        .with_context(|| format!("Failed to resolve path {}", path.display()))?;
    Ok(abs.components().collect())
}

pub fn resolve_base_dir(explicit: Option<&Path>) -> Result<PathBuf> {
    if let Some(dir) = explicit {
        return normalize_dir_path(dir);
    }
    let cwd = std::env::current_dir().context("Failed to get current directory")?;
    let has_config = |dir: &Path| is_missing(&dir.join("config.toml")).is_ok_and(|m| !m);
    if has_config(&cwd) {
        return normalize_dir_path(&cwd);
    }
    if let Ok(exe) = std::env::current_exe()
        && let Some(exe_dir) = exe.parent()
    {
        if has_config(exe_dir) {
            return normalize_dir_path(exe_dir);
        }
        if let Some(root) = exe_dir.parent().and_then(|p| p.parent())
            && has_config(root)
        {
            return normalize_dir_path(root);
        }
    }
    normalize_dir_path(&cwd)
}

/// Whether there is nothing at `path`. A link to a file that can't be reached, for example in a
/// synced folder that isn't there yet, is not nothing.
pub fn is_missing(path: &Path) -> Result<bool> {
    match fs::symlink_metadata(path) {
        Ok(_) => Ok(false),
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => Ok(true),
        Err(err) => Err(err).with_context(|| format!("Could not look at {}", path.display())),
    }
}

pub fn load_config(path: &Path) -> Result<Config> {
    let raw = fs::read_to_string(path)
        .with_context(|| format!("Could not read config at {}", path.display()))?;
    let mut cfg: Config = toml::from_str(&raw).map_err(|err| {
        // Its own text quotes the whole line, which may hold the webhook URL, and this gets logged
        let before = err.span().and_then(|at| raw.get(..at.start)).unwrap_or("");
        anyhow!(
            "Invalid TOML in {}, line {}: {}",
            path.display(),
            before.matches('\n').count() + 1,
            // It can also repeat a value that has the wrong type
            match err.message().rsplit_once(", expected ") {
                Some((msg, wanted)) if msg.starts_with("invalid ") =>
                    format!("a value that doesn't fit, expected {wanted}"),
                _ => err.message().to_string(),
            }
        )
    })?;
    cfg.normalize();
    cfg.validate()?;
    Ok(cfg)
}

/// The settings of a file with a typo that can still be read, line by line.
fn readable_settings(raw: &str) -> toml::Table {
    let mut all = toml::Table::new();
    let mut head = "";
    for line in raw.trim_start_matches('\u{feff}').lines() {
        if line.trim_start().starts_with('[') {
            head = line;
            continue;
        }
        let Ok(one) = format!("{head}\n{line}").parse::<toml::Table>() else {
            continue;
        };
        for (key, value) in one {
            match (all.get_mut(&key), value) {
                (Some(toml::Value::Table(old)), toml::Value::Table(new)) => old.extend(new),
                (_, value) => {
                    all.insert(key, value);
                }
            }
        }
    }
    all
}

/// Only the `[notifications]` part of a config that doesn't load, so that the alert about it still
/// goes out. `None` if not even that part can be read.
pub fn load_notifications_only(path: &Path) -> Option<Config> {
    let raw = fs::read_to_string(path).ok()?;
    let mut table: toml::Table = raw.parse().unwrap_or_else(|_| readable_settings(&raw));
    let mut cfg = Config::default();
    if let Some(toml::Value::Table(mut notifications)) = table.remove("notifications") {
        // The mistake can be in this part too, and must not take the address along
        notifications.retain(|key, value| {
            let one = toml::Table::from_iter([(key.to_string(), value.clone())]);
            one.try_into::<NotificationConfig>().is_ok()
        });
        cfg.notifications = notifications.try_into().ok()?;
    }
    // Older configs have it at the top
    if let Some(url) = table.get("webhook_url").and_then(|url| url.as_str()) {
        cfg.webhook_url = url.to_string();
    }
    cfg.normalize();
    validate_webhook_url(&cfg.notifications.webhook_url).ok()?;
    Some(cfg)
}

pub fn load_or_default_config(path: &Path) -> Result<Config> {
    if is_missing(path)? {
        return Ok(Config::default());
    }
    load_config(path)
}

/// Saves the config. In a file that is already there only what changed is written, so the comments
/// and the layout stay as the user wrote them.
pub fn save_config(path: &Path, cfg: &Config) -> Result<()> {
    let mut normalized = cfg.clone();
    normalized.normalize();
    normalized.validate()?;
    let body = toml::to_string_pretty(&normalized)?;
    if let Some(text) = fs::read_to_string(path)
        .ok()
        .and_then(|old| merge_config_text(&old, &body))
    {
        return atomic_write(path, text.as_bytes());
    }
    save_new_config(path, &normalized)
}

/// Writes the whole config with every setting, whatever was in the file before.
pub fn save_new_config(path: &Path, cfg: &Config) -> Result<()> {
    let body = toml::to_string_pretty(cfg)?;
    let content = format!(
        "# TikTokStreak Configuration\n\
         # Edit directly or run: tiktok-streak config set <key> <value> | add | remove | enable | disable\n\n\
         {body}"
    );
    atomic_write(path, content.as_bytes())
}

/// `old` with the values of `new`, or `None` if it can't hold them as it is laid out now.
fn merge_config_text(old: &str, new: &str) -> Option<String> {
    let mut doc: DocumentMut = old.parse().ok()?;
    let new_doc: DocumentMut = new.parse().ok()?;
    // What an empty file means, so these don't have to be written
    let defaults: Config = toml::from_str("").ok()?;
    let defaults: DocumentMut = toml::to_string_pretty(&defaults).ok()?.parse().ok()?;
    // `normalize` moved these into their sections
    let mut at_the_top = String::new();
    for key in ["browser_path", "webhook_url", "notify_on_success"] {
        at_the_top.push_str(&remove_but_keep_comments(&mut doc, key));
    }
    let targets = doc.get("targets").and_then(Item::as_array_of_tables);
    let before = targets.cloned().unwrap_or_default();
    merge_table(doc.as_table_mut(), new_doc.as_table(), Some(&defaults));
    keep_other_comments(&before, &mut doc);

    let mut text = at_the_top + &doc.to_string();
    if old.contains("\r\n") {
        text = text.replace("\r\n", "\n").replace('\n', "\r\n");
    }
    let mut check: Config = toml::from_str(&text).ok()?;
    check.normalize();
    (toml::to_string_pretty(&check).ok()? == new).then_some(text)
}

/// Removes a setting that is not in a section. The comments above it go to the setting below, or are
/// returned if there is none.
fn remove_but_keep_comments(doc: &mut DocumentMut, key: &str) -> String {
    let above = |doc: &DocumentMut, key: &str| -> String {
        let prefix = doc.key(key).and_then(|k| k.leaf_decor().prefix()?.as_str());
        prefix.unwrap_or("").to_string()
    };
    let comments = above(doc, key);
    let next = doc.iter().skip_while(|(k, _)| *k != key).nth(1);
    let next = next.filter(|(_, item)| item.is_value());
    let next = next.map(|(k, _)| k.to_string());
    doc.remove(key);
    if !comments.contains('#') {
        return String::new();
    }
    let Some(next) = next else {
        return comments;
    };
    let both = comments + &above(doc, &next);
    if let Some(mut next) = doc.key_mut(&next) {
        next.leaf_decor_mut().set_prefix(both);
    }
    String::new()
}

fn merge_table(old: &mut Table, new: &Table, defaults: Option<&Table>) {
    // `is_group = false` and `priority = 0` are only left out because they change nothing
    let changes_nothing = |i: &Item| i.as_bool() == Some(false) || i.as_integer() == Some(0);
    let gone: Vec<String> = old
        .iter()
        .filter(|(key, item)| !new.contains_key(key) && !changes_nothing(item))
        .map(|(key, _)| key.to_string())
        .collect();
    for key in gone {
        old.remove(&key);
    }
    for (key, item) in new {
        let default = defaults.and_then(|d| d.get(key));
        if old.get(key).is_some_and(Item::is_value) && !item.is_value() {
            // `schedule = { .. }` becomes `[schedule]`, with the comments above it
            let above = old.key(key).and_then(|k| k.leaf_decor().prefix()?.as_str());
            let above = format!("\n{}", above.unwrap_or("").trim_start());
            let mut section = without_position(item);
            let first = match &mut section {
                Item::ArrayOfTables(tables) => tables.get_mut(0),
                other => other.as_table_mut(),
            };
            if let Some(first) = first {
                first.decor_mut().set_prefix(above);
            }
            old.remove(key);
            old.insert(key, section);
            continue;
        }
        match (old.get_mut(key), item) {
            (Some(Item::Table(old)), Item::Table(new)) => {
                merge_table(old, new, default.and_then(Item::as_table));
            }
            (Some(Item::ArrayOfTables(old)), Item::ArrayOfTables(new)) => {
                let merged = new.iter().map(|new| merge_target(old, new)).collect();
                *old = merged;
            }
            (Some(Item::Value(old)), Item::Value(new)) => {
                if plain_value(old) != plain_value(new) {
                    let decor = old.decor().clone();
                    *old = new.clone();
                    *old.decor_mut() = decor;
                }
            }
            (Some(old), new) => *old = without_position(new),
            (None, Item::Table(new)) if default.is_some() => {
                let mut table = Table::new();
                merge_table(&mut table, new, default.and_then(Item::as_table));
                if !table.is_empty() {
                    old.insert(key, Item::Table(table));
                }
            }
            (None, new) => {
                if default.is_none_or(|d| d.to_string() != new.to_string()) {
                    old.insert(key, without_position(new));
                }
            }
        }
    }
}

/// Without quotes and spaces, so `'hi'` is the same as `"hi"`.
fn plain_value(value: &Value) -> Option<toml::Table> {
    let value = value.clone().decorated("", "");
    format!("value = {value}").parse().ok()
}

fn is_same_target(a: &Table, b: &Table) -> bool {
    fn id<'a>(t: &'a Table, key: &str) -> Option<&'a str> {
        t.get(key)?.as_str().map(str::trim)
    }
    ["conversation_id", "user_id"]
        .iter()
        .any(|key| id(a, key).is_some() && id(a, key) == id(b, key))
}

/// A target takes the comments right above it along when it goes. What an empty line separates from
/// it is about something else, so that moves on to the next target.
fn keep_other_comments(before: &ArrayOfTables, doc: &mut DocumentMut) {
    let mut comments = String::new();
    for old in before {
        let now = doc
            .get_mut("targets")
            .and_then(Item::as_array_of_tables_mut)
            .and_then(|now| now.iter_mut().find(|now| is_same_target(now, old)));
        let above = old.decor().prefix().and_then(|p| p.as_str());
        let above = above.unwrap_or("").replace("\r\n", "\n");
        if let Some(now) = now {
            if !comments.is_empty() {
                comments.push_str(above.trim_start_matches('\n'));
                now.decor_mut().set_prefix(std::mem::take(&mut comments));
            }
        } else if let Some((other, _)) = above.rsplit_once("\n\n")
            && other.contains('#')
        {
            comments.push_str(other);
            comments.push_str("\n\n");
        }
    }
    if !comments.is_empty() {
        let trailing = doc.trailing().as_str().unwrap_or("").to_string();
        doc.set_trailing(format!(
            "{}{trailing}",
            comments.trim_end_matches("\n\n").to_string() + "\n"
        ));
    }
}

/// The table of a friend or group, with the comments of the one in `old` that has the same ID.
fn merge_target(old: &ArrayOfTables, new: &Table) -> Table {
    let same = old.iter().find(|old| is_same_target(old, new));
    let mut table = match same {
        Some(table) => table.clone(),
        None => Table::new(),
    };
    merge_table(&mut table, new, None);
    table
}

/// A copy that goes to the end of the file, and not to the place it had in its own document.
fn without_position(item: &Item) -> Item {
    let copy = |from: &Table| {
        let mut table = Table::new();
        for (key, item) in from {
            table.insert(key, without_position(item));
        }
        table
    };
    match item {
        Item::Table(table) => Item::Table(copy(table)),
        Item::ArrayOfTables(tables) => Item::ArrayOfTables(tables.iter().map(copy).collect()),
        other => other.clone(),
    }
}

/// Saves a config the user edited by hand exactly as written, with their comments.
pub fn save_config_text(path: &Path, text: &[u8]) -> Result<()> {
    atomic_write(path, text)
}

pub fn load_state(path: &Path) -> Result<State> {
    if is_missing(path)? {
        return Ok(State::default());
    }
    let raw = fs::read_to_string(path)
        .with_context(|| format!("Could not read state at {}", path.display()))?;
    let mut state: State = serde_json::from_str(raw.trim_start_matches('\u{feff}'))
        .with_context(|| {
            format!(
                "{} is damaged. It only says who got a message and what is scheduled, so you can delete it, but then today's messages are sent again",
                path.display()
            )
        })?;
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
    // A link, for example into a folder that is synced, has to stay one
    let target = match fs::read_link(path) {
        Ok(_) => fs::canonicalize(path)
            .with_context(|| format!("{} links to a file that can't be reached", path.display()))?,
        Err(_) => path.to_path_buf(),
    };
    let path = target.as_path();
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
    let mut renamed = fs::rename(&tmp, path);
    // On Windows a virus scanner or sync tool that has the file open blocks this for a moment
    for _ in 0..20 {
        if !cfg!(windows) || renamed.is_ok() {
            break;
        }
        std::thread::sleep(std::time::Duration::from_millis(50));
        renamed = fs::rename(&tmp, path);
    }
    if let Err(err) = renamed {
        let _ = fs::remove_file(&tmp);
        return Err(err).with_context(|| format!("Failed replacing {}", path.display()));
    }
    // Without this a power cut could bring back the old file, and with it a message that was sent
    #[cfg(unix)]
    if let Some(folder) = path.parent() {
        let _ = fs::File::open(folder).and_then(|f| f.sync_all());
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
            handle: None,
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
            handle: None,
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
            handle: None,
            is_group: false,
            enabled: true,
            message: Some("  hi  ".into()),
            days: parse_and_validate_days("MON, fri, mon").unwrap(),
            priority: -1,
        };
        t.normalize();
        assert_eq!(t.days, vec!["mon", "fri"]);
        assert!(t.is_scheduled_for_weekday(Weekday::Monday));
        assert!(!t.is_scheduled_for_weekday(Weekday::Sunday));
        assert!(parse_and_validate_days("funday").is_err());
    }

    #[test]
    fn config_example_toml_parses_and_round_trips_atomically() {
        let raw = include_str!("../config.example.toml");
        let mut cfg: Config = toml::from_str(raw).expect("config.example.toml must parse");
        cfg.normalize();
        cfg.validate().expect("config.example.toml must validate");
        // Copied as it is, it must not send anything to an ID that somebody may have
        assert_eq!(cfg.targets.len(), 0);
        let with_targets = raw
            .replace("\n# [[", "\n[[")
            .replace("\n# label", "\nlabel");
        let with_targets = with_targets
            .replace("\n# user_id", "\nuser_id")
            .replace("\n# conversation_id", "\nconversation_id")
            .replace("\n# is_group", "\nis_group")
            .replace("\n# enabled", "\nenabled");
        let cfg: Config = toml::from_str(&with_targets).unwrap();
        cfg.validate().unwrap();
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
    fn saving_keeps_the_comments_and_the_layout() {
        let dir = std::env::temp_dir().join(format!("ts_comments_{}", std::process::id()));
        let _ = fs::create_dir_all(&dir);
        let path = dir.join("config.toml");
        let old = "# my streaks\nmessage = 'hi' # for everybody\nwebhook_url = \"\"\n\n\
             [schedule] # when\ntime = \"00:01\" # right after midnight\n\n\
             # best friend\n[[targets]]\nlabel = \"Anna (@anna)\"\nuser_id = \"5\"\n\n\
             # from school\n[[targets]]\nlabel = \"Bob (@bob)\" # Robert\nuser_id = \"6\"\nmessage = \"yo\"\n";
        for line_end in ["\n", "\r\n"] {
            fs::write(&path, old.replace('\n', line_end)).unwrap();
            let mut cfg = load_config(&path).unwrap();
            cfg.set_key("schedule.time", "06:30").unwrap();
            cfg.set_key("behavior.pacing_ms", "40").unwrap();
            cfg.targets.remove(0);
            cfg.targets[0].message = None;
            cfg.targets[0].conversation_id = Some("0:1:100:6".into());
            let mut new = cfg.targets[0].clone();
            (new.label, new.user_id) = ("Cara".into(), None);
            new.conversation_id = Some("0:1:100:7".into());
            cfg.targets.push(new);
            save_config(&path, &cfg).unwrap();
            let expected = "# my streaks\nmessage = 'hi' # for everybody\n\n\
                 [schedule] # when\ntime = \"06:30\" # right after midnight\n\n\
                 # from school\n[[targets]]\nlabel = \"Bob (@bob)\" # Robert\nuser_id = \"6\"\n\
                 conversation_id = \"0:1:100:6\"\nenabled = true\n\n\
                 [[targets]]\nlabel = \"Cara\"\nconversation_id = \"0:1:100:7\"\nenabled = true\n\n\
                 [behavior]\npacing_ms = 40\n";
            let saved = fs::read_to_string(&path).unwrap();
            assert_eq!(saved, expected.replace('\n', line_end));
        }
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn removing_a_friend_leaves_the_comments_that_are_not_about_them() {
        let dir = std::env::temp_dir().join(format!("ts_others_{}", std::process::id()));
        fs::create_dir_all(&dir).unwrap();
        let path = dir.join("config.toml");
        let head =
            "[notifications]\nmention = \"\"\n\n# Friends and groups\n# days = [\"mon\"]\n\n";
        let anna = "# best friend\n[[targets]]\nlabel = \"Anna\"\nuser_id = \"5\"\n";
        let bob = "# from school\n[[targets]]\nlabel = \"Bob\"\nuser_id = \"6\"\n";
        for line_end in ["\n", "\r\n"] {
            let old = format!("{head}{anna}\n{bob}").replace('\n', line_end);
            fs::write(&path, old).unwrap();
            let mut cfg = load_config(&path).unwrap();
            for left in [format!("{head}{bob}"), head.trim_end().to_string() + "\n"] {
                cfg.targets.remove(0);
                save_config(&path, &cfg).unwrap();
                // `enabled = true` is written out
                let saved = fs::read_to_string(&path).unwrap();
                let saved = saved.replace(&format!("enabled = true{line_end}"), "");
                assert_eq!(saved, left.replace('\n', line_end));
            }
        }
        fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn comments_above_a_setting_that_moves_are_kept() {
        let path = std::env::temp_dir().join(format!("ts_moved_{}.toml", std::process::id()));
        let anna = "[[targets]]\nlabel = \"Anna\"\nuser_id = \"5\"\n";
        for (old, kept) in [
            (
                "# my header\n\nwebhook_url = \"https://ntfy.sh/x\"\nmessage = \"hi\" # m\n".to_string(),
                "# my header\n\nmessage = \"hi\" # m\n",
            ),
            (
                "message = \"hi\"\n# my browser\nbrowser_path = \"/x\"\n".to_string(),
                "# my browser\nmessage = \"hi\"\n",
            ),
            (
                format!("# top\nmessage = \"hi\"\n# when\nschedule = {{ time = \"07:00\" }}\n# her\n{anna}"),
                "\n# when\n[schedule]\n",
            ),
            (
                "# top\nmessage = \"hi\"\n# all\ntargets = [{ label = \"Anna\", user_id = \"5\" }]\n".to_string(),
                "\n# all\n[[targets]]\n",
            ),
            (
                format!("{anna}is_group = false # no\npriority = 0 # low\n"),
                "is_group = false # no\npriority = 0 # low\n",
            ),
        ] {
            fs::write(&path, &old).unwrap();
            let mut cfg = load_config(&path).unwrap();
            cfg.set_key("behavior.pacing_ms", "40").unwrap();
            save_config(&path, &cfg).unwrap();
            let saved = fs::read_to_string(&path).unwrap();
            assert!(saved.contains(kept), "{old}\n---\n{saved}");
            assert!(saved.contains("# her") == old.contains("# her"), "{saved}");
        }
        fs::remove_file(&path).unwrap();
    }

    #[test]
    fn a_file_that_cannot_keep_its_layout_is_still_saved_in_full() {
        let dir = std::env::temp_dir().join(format!("ts_layout_{}", std::process::id()));
        let _ = fs::create_dir_all(&dir);
        let path = dir.join("config.toml");
        for old in [
            "targets = [{ label = \"Anna\", user_id = \"5\" }]\n",
            "schedule = { time = \"07:00\" }\n[[targets]]\nlabel = \"Anna\"\nuser_id = \"5\"\n",
        ] {
            fs::write(&path, old).unwrap();
            let mut cfg = load_config(&path).unwrap();
            cfg.set_key("schedule.time", "06:30").unwrap();
            cfg.targets[0].enabled = false;
            save_config(&path, &cfg).unwrap();
            let saved = load_config(&path).unwrap();
            assert_eq!(saved.schedule.time, "06:30");
            assert!(!saved.targets[0].enabled);
        }
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn the_alert_address_of_an_older_config_is_found() {
        let path = std::env::temp_dir().join(format!("ts_old_alert_{}.toml", std::process::id()));
        fs::write(
            &path,
            "webhook_url = \"https://ntfy.sh/x\"\nmesage = \"typo\"\n",
        )
        .unwrap();
        let cfg = load_notifications_only(&path);
        let broken =
            "message = hi\n[notifications] # alerts\nwebhook_url = \"https://ntfy.sh/y\"\n";
        fs::write(&path, broken).unwrap();
        let commented = load_notifications_only(&path).unwrap();
        assert_eq!(commented.notifications.webhook_url, "https://ntfy.sh/y");
        // A mistake next to the address, or above it in an older config
        let url = "webhook_url = \"https://ntfy.sh/z\"\n";
        for text in [
            format!("[notifications]\n{url}notify_on_sucess = true\n"),
            format!("[notifications]\n{url}mention = 123\n"),
            format!("[notifications]\nnotify_on_success = True\n{url}"),
            format!("[notifications]\n{url}mention = <@123>\n[[targets]]\nlabel = \"A\"\n"),
            format!("{url}message = hi\n[schedule]\ntime = \"01:00\"\n"),
            format!("message = hi\n[ notifications ]\n{url}"),
        ] {
            fs::write(&path, &text).unwrap();
            let found = load_notifications_only(&path).map(|c| c.notifications.webhook_url);
            assert_eq!(found.as_deref(), Some("https://ntfy.sh/z"), "{text}");
        }
        fs::remove_file(&path).unwrap();
        assert_eq!(cfg.unwrap().notifications.webhook_url, "https://ntfy.sh/x");
    }

    #[cfg(unix)]
    #[test]
    fn a_linked_file_stays_a_link() {
        let dir = std::env::temp_dir().join(format!("ts_link_{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(dir.join("synced")).unwrap();
        let (real, link) = (dir.join("synced/state.json"), dir.join("state.json"));
        fs::write(&real, "{}").unwrap();
        std::os::unix::fs::symlink(&real, &link).unwrap();
        save_state(&link, &State::default()).unwrap();
        assert!(fs::read_link(&link).is_ok());
        assert!(fs::read_to_string(&real).unwrap().contains("sent"));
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

    #[test]
    fn schedule_time_takes_only_digits() {
        for bad in [
            "+1:05", "01:+5", "+1:+5", " 1:05", "1:005", "24:00", "00:60",
        ] {
            let cfg = ScheduleConfig {
                time: bad.into(),
                ..Default::default()
            };
            assert!(cfg.parse_hh_mm().is_err(), "{bad:?} was accepted");
        }
    }

    #[test]
    fn a_handle_never_matches_a_friend_whose_handle_only_starts_the_same() {
        let friends = |labels: &[&str]| -> Vec<Target> {
            let target = |label: &&str| Target {
                label: label.to_string(),
                user_id: Some("5".into()),
                conversation_id: None,
                handle: None,
                is_group: false,
                enabled: true,
                message: None,
                days: vec![],
                priority: 0,
            };
            labels.iter().map(target).collect()
        };
        assert!(find_exact(&friends(&["Anna (@anna)", "Hannah", "@anna"]), "@ann").is_empty());
        for query in ["@anna", "@Anna", " @anna ", "anna"] {
            assert_eq!(find_exact(&friends(&["Anna (@anna)"]), query), [0]);
        }
        // With both, `@anna` is the handle and `anna` is the label
        let both = friends(&["Anna", "Annie (@anna)"]);
        assert_eq!(find_exact(&both, "@anna"), [1]);
        assert_eq!(find_exact(&both, "anna"), [0]);
        assert!(find_exact(&both, "@").is_empty());
    }

    #[test]
    fn broken_config_error_names_the_line_but_never_quotes_it() {
        let dir = std::env::temp_dir().join(format!("ts_cfg_leak_{}", std::process::id()));
        let _ = fs::create_dir_all(&dir);
        let p = dir.join("config.toml");
        let broken = "message = \"x\"\n[notifications]\nwebhook_url = \"https://discord.com/api/webhooks/1/SECRET\n";
        fs::write(&p, broken).unwrap();
        let err = format!("{:#}", load_config(&p).unwrap_err());
        assert!(!err.contains("SECRET"), "{err}");
        assert!(err.contains("line 3"), "{err}");

        fs::write(&p, "\nnotifications = \"https://discord.com/SECRET\"").unwrap();
        let err = format!("{:#}", load_config(&p).unwrap_err());
        assert!(!err.contains("SECRET") && err.contains("line 2"), "{err}");
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn files_saved_with_a_byte_order_mark_still_load() {
        let dir = std::env::temp_dir().join(format!("ts_bom_{}", std::process::id()));
        let _ = fs::create_dir_all(&dir);
        let (cfg, state) = (dir.join("config.toml"), dir.join("state.json"));
        fs::write(&cfg, "\u{feff}message = \"x\"\n").unwrap();
        fs::write(&state, "\u{feff}{\"sent\":{}}").unwrap();
        assert_eq!(load_config(&cfg).unwrap().message, "x");
        assert!(load_state(&state).is_ok());
        let _ = fs::remove_dir_all(&dir);
    }

    // A virus scanner or a sync tool can hold a file open for a moment
    #[cfg(windows)]
    #[test]
    fn saving_waits_for_a_file_that_is_briefly_held_open() {
        use std::os::windows::fs::OpenOptionsExt;
        let dir = std::env::temp_dir().join(format!("ts_held_{}", std::process::id()));
        fs::create_dir_all(&dir).unwrap();
        let path = dir.join("state.json");
        save_state(&path, &State::default()).unwrap();
        let held = fs::OpenOptions::new()
            .read(true)
            .share_mode(1)
            .open(&path)
            .unwrap();
        let release = std::thread::spawn(move || {
            std::thread::sleep(std::time::Duration::from_millis(150));
            drop(held);
        });
        save_state(&path, &State::default()).unwrap();
        release.join().unwrap();
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn todays_record_survives_a_change_of_the_targets_ids() {
        let friend = |uid: &str, cid: Option<&str>| Target {
            label: uid.into(),
            user_id: Some(uid.into()),
            conversation_id: cid.map(str::to_string),
            handle: None,
            is_group: false,
            enabled: true,
            message: None,
            days: vec![],
            priority: 0,
        };
        let record = |date: &str| SentRecord {
            label: "x".into(),
            date: date.into(),
            time: "00:01:05".into(),
            message: "🔥".into(),
            confirmed: true,
            anchors: vec![],
        };
        let (bob, cara) = ("0:1:100:202", "0:1:100:203");

        // Bob was added before the first chat with him, and `conversation_id` was filled in later
        let mut state = State::default();
        state.sent.insert("uid:202".into(), record("2027-01-02"));
        state
            .sent
            .insert(format!("cid:{cara}"), record("2027-01-02"));
        let targets = [friend("202", Some(bob)), friend("203", Some(cara))];
        state.follow_changed_keys(&targets);
        assert_eq!(state.sent.len(), 2);
        assert!(state.sent.contains_key(&targets[0].state_key()));
        assert!(state.sent.contains_key(&targets[1].state_key()));

        // Removed and added again while the inbox did not load. An older leftover doesn't win.
        state.sent.insert("uid:202".into(), record("2026-12-31"));
        let targets = [friend("202", None), friend("203", Some(cara))];
        state.follow_changed_keys(&targets);
        assert_eq!(state.sent["uid:202"].date, "2027-01-02");
        assert_eq!(state.sent.len(), 2);

        // A chat with yourself: your own ID is also in the keys of friends who were removed
        for cid in [Some("0:1:100:100"), None] {
            let mut state = State::default();
            for key in [bob, cara] {
                state
                    .sent
                    .insert(format!("cid:{key}"), record("2027-01-02"));
            }
            let me = friend("100", cid);
            state.follow_changed_keys(std::slice::from_ref(&me));
            assert!(!state.sent.contains_key(&me.state_key()), "{cid:?}");
        }
    }

    fn target(uid: Option<&str>, cid: Option<&str>) -> Target {
        Target {
            label: "Anna".into(),
            user_id: uid.map(str::to_string),
            conversation_id: cid.map(str::to_string),
            handle: None,
            is_group: false,
            enabled: true,
            message: None,
            days: vec![],
            priority: 0,
        }
    }

    #[test]
    fn a_friend_by_user_id_and_by_conversation_id_is_one_friend() {
        let by_uid = target(Some("202"), None);
        let by_cid = target(None, Some("0:1:100:202"));
        assert!(by_uid.same_identity(&by_cid) && by_cid.same_identity(&by_uid));
        assert!(!by_uid.same_identity(&target(None, Some("0:1:100:203"))));
        // Your own account next to a friend: with both IDs there is no doubt, even when the friend
        // only has a conversation_id
        let me = target(Some("100"), Some("0:1:100:100"));
        assert!(!me.same_identity(&target(Some("202"), Some("0:1:100:202"))));
        assert!(!me.same_identity(&target(None, Some("0:1:100:202"))));
    }

    #[test]
    fn follow_changed_keys_ignores_cid_prefix_and_empty_label_handle() {
        // User ID "1" must not match the "1" in "cid:0:1:100:202"
        let mut state = State::default();
        state.sent.insert(
            "cid:0:1:100:202".into(),
            SentRecord {
                label: "Other".into(),
                date: "2027-01-02".into(),
                time: "00:01:00".into(),
                message: "🔥".into(),
                confirmed: true,
                anchors: vec![],
            },
        );
        let t = target(Some("1"), None);
        state.follow_changed_keys(&[t]);
        assert!(state.sent.contains_key("cid:0:1:100:202"));
        assert!(!state.sent.contains_key("uid:1"));

        // Empty handle markers in labels return None, never Some("")
        let mut empty_h = target(Some("2"), None);
        empty_h.label = "Anna (@)".into();
        assert_eq!(empty_h.handle(), None);
        empty_h.label = "@".into();
        assert_eq!(empty_h.handle(), None);

        // Signature round-trip handles pipe characters in exe paths
        let sched = ScheduleConfig::default();
        let dir = Path::new("/tmp/streak");
        let exe = Path::new("/opt/a|b/tiktok-streak");
        let sig = sched.signature(exe, dir, 180);
        assert_eq!(ScheduleConfig::signature_exe(&sig, dir), Some(exe));
    }

    #[test]
    fn the_conversation_id_tells_whether_it_is_a_group() {
        // `is_group` is easy to leave out when a group is added by hand
        let mut group = target(None, Some("7000000000000000009"));
        group.normalize();
        assert!(group.is_group);
        let mut friend = target(None, Some("0:1:100:202"));
        friend.is_group = true;
        friend.normalize();
        assert!(!friend.is_group);
    }

    #[test]
    fn the_handle_is_only_written_when_the_label_does_not_have_it() {
        let mut t = target(Some("1"), None);
        t.set_handle("anna");
        assert_eq!(
            (t.handle(), t.handle.as_deref()),
            (Some("anna"), Some("anna"))
        );
        t.label = "Anna (@anna)".into();
        t.set_handle("Anna");
        assert_eq!((t.handle(), t.handle.as_deref()), (Some("anna"), None));
        t.set_handle("anna.new");
        assert_eq!(t.handle(), Some("anna.new"));
    }

    #[test]
    fn a_record_of_tomorrow_counts_for_today() {
        let record = |date: &str| SentRecord {
            label: "x".into(),
            date: date.into(),
            time: "00:01:05".into(),
            message: "🔥".into(),
            confirmed: true,
            anchors: vec![],
        };
        for (date, expected) in [
            ("2026-12-30", false),
            ("2026-12-31", true),
            ("2027-01-01", true),
            ("2027-01-02", false),
            ("", false),
        ] {
            assert_eq!(record(date).is_for("2026-12-31"), expected, "{date}");
        }
    }

    #[cfg(unix)]
    #[test]
    fn a_link_to_a_file_that_is_not_there_is_an_error_and_stays() {
        let dir = std::env::temp_dir().join(format!("ts_dangling_{}", std::process::id()));
        fs::create_dir_all(&dir).unwrap();
        let (config, state) = (dir.join("config.toml"), dir.join("state.json"));
        assert!(load_or_default_config(&config).is_ok() && load_state(&state).is_ok());
        for path in [&config, &state] {
            std::os::unix::fs::symlink("/not/mounted/file", path).unwrap();
        }
        assert!(load_or_default_config(&config).is_err());
        assert!(load_state(&state).is_err());
        assert!(save_state(&state, &State::default()).is_err());
        assert!(fs::read_link(&state).is_ok());
        fs::remove_dir_all(&dir).unwrap();
    }
}
