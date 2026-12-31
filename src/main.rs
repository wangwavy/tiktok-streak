mod cdp;
mod config;
mod lock;
mod schedule;
mod tiktok;

use anyhow::{Context, Result, anyhow};
use cdp::BrowserSession;
use clap::{Parser, Subcommand};
use config::{
    Config, SentRecord, State, Target, is_discord_webhook, is_slack_webhook, load_config,
    load_or_default_config, load_state, local_now_parts, local_snapshot, local_time_now,
    parse_and_validate_days, parse_discord_allowed_mentions, redact_webhook_url, resolve_base_dir,
    save_config, save_config_text, save_state,
};
use lock::{LockError, RunLock};
use serde_json::json;
use std::collections::BTreeMap;
use std::fs::OpenOptions;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::process::ExitCode;
use std::time::{Duration, Instant};
use tokio::time::{sleep, timeout};

const MAX_LOG_BYTES: u64 = 512 * 1024;
const DISCORD_MAX_CHARS: usize = 2000;

#[derive(Parser)]
#[command(
    name = "tiktok-streak",
    version,
    about = "Fast, headless Rust TikTok streak keeper with immutable IDs and auto-scheduling"
)]
struct Cli {
    /// Directory containing config.toml, state.json, and .profile
    #[arg(long, global = true)]
    dir: Option<PathBuf>,

    #[command(subcommand)]
    command: Commands,
}

#[derive(Subcommand)]
enum Commands {
    /// Open a visible browser once to sign into TikTok and persist the session
    Login,
    /// Clear saved session and immediately open browser to sign in again
    Relogin,
    /// Delete the saved .profile session
    Logout,
    /// Check session cookie, scheduled task, and today's send status
    Status,
    /// List inbox conversations with their immutable conversation_id
    List,
    /// View, edit, initialize, or update config.toml settings
    Config {
        #[command(subcommand)]
        action: ConfigAction,
    },
    /// Add a friend (@handle) or group (--group "Name") to config.toml using immutable IDs
    Add {
        /// Friend @handle (or group name when --group is passed)
        target: String,
        /// Treat target as a group chat name in your inbox
        #[arg(long)]
        group: bool,
        /// Optional friendly display label override
        #[arg(long)]
        label: Option<String>,
        /// Optional per-target custom message override
        #[arg(long)]
        message: Option<String>,
        /// Optional weekday schedule (comma-separated, e.g. mon,tue,wed,thu,fri)
        #[arg(long)]
        days: Option<String>,
        /// Optional send priority (lower numbers run first; default 0)
        #[arg(long, allow_negative_numbers = true)]
        priority: Option<i32>,
    },
    /// Remove a friend or group from config.toml by exact label/ID or unique substring
    Remove {
        /// Label, @handle, user_id, or conversation_id
        query: String,
        /// Allow removing multiple matching targets at once
        #[arg(long)]
        all: bool,
    },
    /// Enable one or more paused targets in config.toml
    Enable {
        /// Label, @handle, user_id, or conversation_id
        query: String,
        /// Enable all matching targets
        #[arg(long)]
        all: bool,
    },
    /// Pause one or more targets in config.toml without deleting their IDs
    Disable {
        /// Label, @handle, user_id, or conversation_id
        query: String,
        /// Disable all matching targets
        #[arg(long)]
        all: bool,
    },
    /// Set or clear a custom per-target message override
    SetMessage {
        /// Label, @handle, user_id, or conversation_id
        query: String,
        /// Custom message text (omit with --clear to revert to global default)
        message: Option<String>,
        /// Clear custom override and use global config message
        #[arg(long, conflicts_with = "message")]
        clear: bool,
    },
    /// Resolve a @handle to its immutable numeric user_id
    Resolve {
        /// TikTok handle (with or without @)
        handle: String,
    },
    /// Manage the OS scheduled task (Windows Task Scheduler, macOS launchd, Linux systemd/cron)
    Schedule {
        #[command(subcommand)]
        action: ScheduleAction,
    },
    /// Run a 24/7 built-in scheduler loop (ideal for Docker, VPS, or headless servers)
    Daemon {
        /// Skip the initial startup catch-up run (wait directly until next schedule.time)
        #[arg(long)]
        no_startup_run: bool,
        /// Print detailed per-phase timing breakdown and chat logs
        #[arg(short, long)]
        verbose: bool,
        /// Append run output into a log file (rotates automatically above 512 KiB)
        #[arg(long)]
        log_file: Option<PathBuf>,
    },
    /// Send streak messages to all due targets (headless by default)
    Run {
        /// Show the browser window while running
        #[arg(long)]
        headed: bool,
        /// Ignore today's already-sent state (and weekday filters) and resend
        #[arg(long)]
        force: bool,
        /// Filter to targets matching label, user_id, or conversation_id
        #[arg(long)]
        only: Option<String>,
        /// Override the message text for this run
        #[arg(long)]
        message: Option<String>,
        /// Print detailed per-phase timing breakdown and chat logs
        #[arg(short, long)]
        verbose: bool,
        /// Skip automatic scheduled task sync on this run
        #[arg(long)]
        no_schedule_sync: bool,
        /// Retry failed runs per `schedule.retry_count` (set by the scheduled task)
        #[arg(long, hide = true, conflicts_with_all = ["headed", "force", "only", "message"])]
        retry: bool,
        /// Append run output into a log file (rotates automatically above 512 KiB)
        #[arg(long)]
        log_file: Option<PathBuf>,
    },
}

#[derive(Subcommand)]
enum ConfigAction {
    /// Print all active settings (webhook tokens redacted)
    Show,
    /// Set any config key (e.g. `schedule.time 00:00`, `message "🔥"`, `behavior.pacing_ms 40`)
    Set { key: String, value: String },
    /// Create a starter config.toml if missing
    Init {
        /// Overwrite existing config.toml
        #[arg(long)]
        force: bool,
    },
    /// Open a copy of config.toml in your default editor and save only after validation passes
    Edit,
    /// Validate config.toml and print any errors
    Validate,
}

#[derive(Subcommand)]
enum ScheduleAction {
    /// Install or update the OS scheduled task from config.toml [schedule]
    Install,
    /// Show current OS scheduled task status
    Status,
    /// Remove the OS scheduled task
    Remove,
}

struct Logger {
    path: Option<PathBuf>,
    file: Option<std::fs::File>,
    opened: bool,
    bytes: u64,
    rotation_failed: bool,
}

impl Logger {
    fn open_file(p: &Path, write_header: bool) -> (Option<std::fs::File>, u64, bool) {
        let mut rotation_failed = false;
        if let Ok(meta) = std::fs::metadata(p)
            && meta.len() > MAX_LOG_BYTES
        {
            let backup = p.with_extension("log.prev");
            if let Err(err) = std::fs::rename(p, &backup) {
                eprintln!(
                    "Warning: could not rotate log file {} -> {}: {err}",
                    p.display(),
                    backup.display()
                );
                rotation_failed = true;
            }
        }
        let mut f = match OpenOptions::new().create(true).append(true).open(p) {
            Ok(f) => f,
            Err(err) => {
                eprintln!("Warning: could not open log file {}: {err}", p.display());
                return (None, 0, rotation_failed);
            }
        };
        let mut bytes = f.metadata().map(|m| m.len()).unwrap_or(0);
        if write_header {
            let (date, time) = local_now_parts();
            let hdr = format!("\n--- run {date} {time} ---\n");
            if f.write_all(hdr.as_bytes()).is_ok() {
                bytes = bytes.saturating_add(hdr.len() as u64);
            }
        }
        (Some(f), bytes, rotation_failed)
    }

    fn new(path: Option<&Path>) -> Self {
        Self {
            path: path.map(Path::to_path_buf),
            file: None,
            opened: false,
            bytes: 0,
            rotation_failed: false,
        }
    }

    fn ensure_open(&mut self) {
        if self.opened {
            return;
        }
        self.opened = true;
        if let Some(ref p) = self.path {
            let (file, bytes, rotation_failed) = Self::open_file(p, true);
            self.file = file;
            self.bytes = bytes;
            self.rotation_failed = rotation_failed;
        }
    }

    fn rotate_if_needed(&mut self) {
        let Some(ref p) = self.path else {
            return;
        };
        if !self.opened || self.rotation_failed {
            return;
        }
        if self.bytes > MAX_LOG_BYTES {
            self.file = None;
            let (file, bytes, failed) = Self::open_file(p, false);
            self.file = file;
            self.bytes = bytes;
            self.rotation_failed = failed;
        }
    }

    fn write_line(&mut self, line: &str) {
        self.ensure_open();
        self.rotate_if_needed();
        if let Some(f) = &mut self.file
            && f.write_all(line.as_bytes()).is_ok()
        {
            self.bytes = self.bytes.saturating_add(line.len() as u64);
        }
    }

    fn info(&mut self, msg: &str) {
        println!("{msg}");
        if self.path.is_some() {
            let line = format!("[{}] {msg}\n", local_time_now());
            self.write_line(&line);
        }
    }

    fn error(&mut self, msg: &str) {
        eprintln!("{msg}");
        if self.path.is_some() {
            let line = format!("[{}] ERROR: {msg}\n", local_time_now());
            self.write_line(&line);
        }
    }
}

#[tokio::main(flavor = "current_thread")]
async fn main() -> ExitCode {
    match real_main().await {
        Ok(code) => code,
        Err(err) => {
            eprintln!("Error: {err:#}");
            ExitCode::FAILURE
        }
    }
}

async fn real_main() -> Result<ExitCode> {
    let cli = Cli::parse();
    let base_dir = resolve_base_dir(cli.dir.as_deref())?;
    let config_path = base_dir.join("config.toml");
    let state_path = base_dir.join("state.json");
    let profile_dir = base_dir.join(".profile");

    match cli.command {
        Commands::Logout => {
            let _lock = RunLock::acquire_anyhow(&base_dir)?;
            clear_profile(&profile_dir)?;
            Ok(ExitCode::SUCCESS)
        }

        Commands::Relogin => {
            let _lock = RunLock::acquire_anyhow(&base_dir)?;
            clear_profile(&profile_dir)?;
            cmd_login(&base_dir, &config_path, &state_path, &profile_dir).await
        }

        Commands::Login => {
            let _lock = RunLock::acquire_anyhow(&base_dir)?;
            cmd_login(&base_dir, &config_path, &state_path, &profile_dir).await
        }

        Commands::Config { action } => cmd_config(action, &base_dir, &config_path, &state_path),

        Commands::Status => {
            let _lock = RunLock::acquire_anyhow(&base_dir)?;
            let cfg = load_config(&config_path)?;
            let state = load_state(&state_path)?;
            let snap = local_snapshot();

            let mut browser = BrowserSession::launch(
                &profile_dir,
                true,
                cfg.behavior.browser_path.as_deref(),
                false,
            )
            .await?;
            let has_cookie = browser.has_tiktok_session().await.unwrap_or(false);
            browser.close(false).await;

            let task_installed = schedule::task_exists(&cfg.schedule).unwrap_or(false);

            println!(
                "Session  : {}",
                if has_cookie {
                    "OK (sessionid present)"
                } else {
                    "MISSING — run `tiktok-streak login`"
                }
            );
            println!("Config   : {}", config_path.display());
            println!("Message  : {}", cfg.message);
            println!(
                "Schedule : {} (time={}, boot_catchup={} [{}s], task={})",
                if cfg.schedule.enabled {
                    "enabled"
                } else {
                    "disabled"
                },
                cfg.schedule.time,
                cfg.schedule.run_on_boot,
                cfg.schedule.boot_delay_secs,
                if task_installed {
                    "installed"
                } else {
                    "not installed"
                }
            );
            println!("Today    : {} ({})", snap.date, snap.weekday);
            println!("Targets  : {} configured", cfg.targets.len());

            for t in &cfg.targets {
                let key = t.state_key();
                let last = state.sent.get(&key);
                let status = if !t.enabled {
                    "disabled"
                } else if !t.is_scheduled_for_weekday(snap.weekday) {
                    "off-day"
                } else {
                    match last.filter(|r| r.date == snap.date) {
                        Some(r) if r.confirmed => "sent today",
                        Some(_) => "sent today, not confirmed",
                        None => "due",
                    }
                };
                let kind = if t.is_group { "group" } else { "dm" };
                let last_str = last
                    .map(|r| format!("{} {}", r.date, r.time))
                    .unwrap_or_else(|| "never".to_string());
                let msg_note = t
                    .message
                    .as_deref()
                    .map(|m| format!(" [msg: \"{m}\"]"))
                    .unwrap_or_default();
                println!(
                    "  - [{kind}] {}{msg_note}: {status} (last: {last_str})",
                    t.label
                );
            }
            Ok(ExitCode::SUCCESS)
        }

        Commands::List => {
            let _lock = RunLock::acquire_anyhow(&base_dir)?;
            let cfg = load_or_default_config(&config_path)?;
            let mut browser = BrowserSession::launch(
                &profile_dir,
                true,
                cfg.behavior.browser_path.as_deref(),
                cfg.behavior.block_media,
            )
            .await?;
            let rows = tiktok::list_inbox_conversations(&mut browser).await;
            browser.close(false).await;
            let rows = rows?;

            println!("Found {} conversation(s) in inbox:\n", rows.len());
            for r in rows {
                let kind = if r.is_group { "group" } else { "dm   " };
                let configured = cfg.targets.iter().any(|t| {
                    t.conversation_id.as_deref() == Some(r.cid.as_str())
                        || (!r.is_group
                            && t.user_id
                                .as_deref()
                                .map(|uid| r.cid.split(':').any(|part| part == uid))
                                .unwrap_or(false))
                });
                let mark = if configured { "*" } else { " " };
                println!(
                    " {mark}[{kind}] {:<30} conversation_id = \"{}\"",
                    r.nick, r.cid
                );
            }
            println!("\n(* = already in config.toml)");
            Ok(ExitCode::SUCCESS)
        }

        Commands::Add {
            target,
            group,
            label,
            message,
            days,
            priority,
        } => {
            // Validate all CLI flags BEFORE spawning Chrome
            if target.trim().is_empty() {
                return Err(anyhow!("Target cannot be empty"));
            }
            if !group {
                let _ = tiktok::validate_tiktok_handle(&target)?;
            }
            let cleaned_label = match label {
                Some(l) => {
                    let t = l.trim();
                    if t.is_empty() {
                        return Err(anyhow!("`--label` cannot be empty or whitespace"));
                    }
                    Some(t.to_string())
                }
                None => None,
            };
            let cleaned_message = match message {
                Some(m) => {
                    let t = m.trim();
                    if t.is_empty() {
                        return Err(anyhow!("`--message` cannot be empty or whitespace"));
                    }
                    Some(t.to_string())
                }
                None => None,
            };
            let days_vec = match days.as_deref() {
                Some(d) => parse_and_validate_days(d)?,
                None => Vec::new(),
            };

            let _lock = RunLock::acquire_anyhow(&base_dir)?;
            let mut cfg = load_or_default_config(&config_path)?;
            let mut state = load_state(&state_path)?;

            let mut browser = BrowserSession::launch(
                &profile_dir,
                true,
                cfg.behavior.browser_path.as_deref(),
                cfg.behavior.block_media,
            )
            .await?;

            let resolve_result: Result<Target> = async {
                if group {
                    let rows = tiktok::list_inbox_conversations(&mut browser).await?;
                    let q = target.trim().to_lowercase();
                    let matches: Vec<_> = rows
                        .into_iter()
                        .filter(|r| r.is_group && r.nick.to_lowercase().contains(&q))
                        .collect();
                    let chosen = if let Some(exact) =
                        matches.iter().find(|r| r.nick.to_lowercase() == q)
                    {
                        exact
                    } else if matches.len() == 1 {
                        &matches[0]
                    } else if matches.is_empty() {
                        return Err(anyhow!(
                            "Group matching {:?} not found in inbox. Run `tiktok-streak list` to inspect names.",
                            target
                        ));
                    } else {
                        let names = matches
                            .iter()
                            .map(|r| format!("\"{}\" ({})", r.nick, r.cid))
                            .collect::<Vec<_>>()
                            .join(", ");
                        return Err(anyhow!(
                            "Multiple groups matched {:?}: {names}. Pass the exact group name.",
                            target
                        ));
                    };
                    Ok(Target {
                        label: cleaned_label.clone().unwrap_or_else(|| chosen.nick.clone()),
                        user_id: None,
                        conversation_id: Some(chosen.cid.clone()),
                        is_group: true,
                        enabled: true,
                        message: cleaned_message.clone(),
                        days: days_vec.clone(),
                        priority: priority.unwrap_or(0),
                    })
                } else {
                    let clean_handle = tiktok::validate_tiktok_handle(&target)?;
                    let user = tiktok::resolve_handle(&mut browser, &clean_handle).await?;
                    let uid = user.uid.ok_or_else(|| {
                        anyhow!("Could not extract numeric user_id for @{clean_handle}")
                    })?;
                    let handle = user.unique_id.unwrap_or(clean_handle);
                    let nick = user.nickname.unwrap_or_else(|| handle.clone());

                    let cid = tiktok::list_inbox_conversations(&mut browser)
                        .await
                        .ok()
                        .and_then(|rows| {
                            rows.into_iter()
                                .find(|r| !r.is_group && r.cid.split(':').any(|part| part == uid))
                                .map(|r| r.cid)
                        });

                    Ok(Target {
                        label: cleaned_label
                            .clone()
                            .unwrap_or_else(|| format!("{nick} (@{handle})")),
                        user_id: Some(uid),
                        conversation_id: cid,
                        is_group: false,
                        enabled: true,
                        message: cleaned_message.clone(),
                        days: days_vec.clone(),
                        priority: priority.unwrap_or(0),
                    })
                }
            }
            .await;

            browser.close(false).await;
            let new_target = resolve_result?;

            if let Some(existing) = cfg
                .targets
                .iter_mut()
                .find(|t| t.same_identity(&new_target))
            {
                let old_key = existing.state_key();
                if let Some(custom_label) = cleaned_label {
                    existing.label = custom_label;
                }
                if new_target.user_id.is_some() {
                    existing.user_id = new_target.user_id.clone();
                }
                if new_target.conversation_id.is_some() {
                    existing.conversation_id = new_target.conversation_id.clone();
                }
                if cleaned_message.is_some() {
                    existing.message = cleaned_message;
                }
                if !days_vec.is_empty() {
                    existing.days = days_vec;
                }
                if let Some(p) = priority {
                    existing.priority = p;
                }
                existing.enabled = true;
                let new_key = existing.state_key();
                let updated_label = existing.label.clone();

                // Save config first; only migrate state.json after config persisted cleanly.
                save_config(&config_path, &cfg)?;
                if old_key != new_key
                    && let Some(rec) = state.sent.remove(&old_key)
                {
                    state.sent.insert(new_key, rec);
                    save_state(&state_path, &state)?;
                }
                println!("Updated existing target in config.toml: {updated_label}");
            } else {
                let added_label = new_target.label.clone();
                let added_uid = new_target.user_id.clone();
                let added_cid = new_target.conversation_id.clone();
                cfg.targets.push(new_target);
                save_config(&config_path, &cfg)?;
                println!(
                    "Added {added_label} (user_id={added_uid:?}, conversation_id={added_cid:?}) to {}",
                    config_path.display()
                );
            }
            Ok(ExitCode::SUCCESS)
        }

        Commands::Remove { query, all } => {
            let _lock = RunLock::acquire_anyhow(&base_dir)?;
            let mut cfg = load_config(&config_path)?;
            let indices = select_matching_indices(&cfg.targets, &query, all, true)?;
            let mut removed = Vec::with_capacity(indices.len());
            for &idx in indices.iter().rev() {
                removed.push(cfg.targets.remove(idx).label);
            }
            removed.reverse();
            save_config(&config_path, &cfg)?;
            println!(
                "Removed {} target(s) ({} remaining): {}",
                removed.len(),
                cfg.targets.len(),
                removed.join(", ")
            );
            Ok(ExitCode::SUCCESS)
        }

        Commands::Enable { query, all } => {
            let _lock = RunLock::acquire_anyhow(&base_dir)?;
            let mut cfg = load_config(&config_path)?;
            let indices = select_matching_indices(&cfg.targets, &query, all, true)?;
            let mut labels = Vec::with_capacity(indices.len());
            for &idx in &indices {
                cfg.targets[idx].enabled = true;
                labels.push(cfg.targets[idx].label.clone());
            }
            save_config(&config_path, &cfg)?;
            println!("Enabled: {}", labels.join(", "));
            Ok(ExitCode::SUCCESS)
        }

        Commands::Disable { query, all } => {
            let _lock = RunLock::acquire_anyhow(&base_dir)?;
            let mut cfg = load_config(&config_path)?;
            let indices = select_matching_indices(&cfg.targets, &query, all, true)?;
            let mut labels = Vec::with_capacity(indices.len());
            for &idx in &indices {
                cfg.targets[idx].enabled = false;
                labels.push(cfg.targets[idx].label.clone());
            }
            save_config(&config_path, &cfg)?;
            println!("Disabled: {}", labels.join(", "));
            Ok(ExitCode::SUCCESS)
        }

        Commands::SetMessage {
            query,
            message,
            clear,
        } => {
            let trimmed = message.as_deref().map(str::trim);
            if !clear && trimmed.map(|s| s.is_empty()).unwrap_or(true) {
                return Err(anyhow!(
                    "Provide a non-empty message, or pass --clear to revert to global default"
                ));
            }
            let _lock = RunLock::acquire_anyhow(&base_dir)?;
            let mut cfg = load_config(&config_path)?;
            let indices = select_matching_indices(&cfg.targets, &query, false, false)?;
            let idx = indices[0];
            cfg.targets[idx].message = if clear {
                None
            } else {
                trimmed.map(str::to_string)
            };
            let label = cfg.targets[idx].label.clone();
            let shown = cfg.targets[idx]
                .message
                .as_deref()
                .map(|m| format!("\"{m}\""))
                .unwrap_or_else(|| "(global default)".to_string());
            save_config(&config_path, &cfg)?;
            println!("Updated message for {label} -> {shown}");
            Ok(ExitCode::SUCCESS)
        }

        Commands::Resolve { handle } => {
            let clean = tiktok::validate_tiktok_handle(&handle)?;
            let _lock = RunLock::acquire_anyhow(&base_dir)?;
            let cfg = load_or_default_config(&config_path)?;
            let mut browser = BrowserSession::launch(
                &profile_dir,
                true,
                cfg.behavior.browser_path.as_deref(),
                cfg.behavior.block_media,
            )
            .await?;
            let res = tiktok::resolve_handle(&mut browser, &clean).await;
            browser.close(false).await;
            let user = res?;
            println!(
                "Handle   : @{}",
                user.unique_id.as_deref().unwrap_or(&clean)
            );
            println!("Nickname : {}", user.nickname.as_deref().unwrap_or("-"));
            println!("user_id  : {}", user.uid.as_deref().unwrap_or("-"));
            Ok(ExitCode::SUCCESS)
        }

        Commands::Schedule { action } => {
            let _lock = RunLock::acquire_anyhow(&base_dir)?;
            let cfg = load_or_default_config(&config_path)?;
            let mut state = load_state(&state_path)?;
            let exe = std::env::current_exe().context("Failed to locate current executable")?;
            match action {
                ScheduleAction::Install => {
                    if !cfg.schedule.enabled {
                        return Err(anyhow!(
                            "`schedule.enabled` is false in config.toml. Run `tiktok-streak config set schedule.enabled true` first."
                        ));
                    }
                    // Install new task BEFORE removing any old renamed task (atomic cutover)
                    schedule::install_task(
                        &cfg.schedule,
                        &exe,
                        &base_dir,
                        cfg.behavior.run_timeout_secs,
                    )?;
                    if let Some(prev) = state.installed_task_name.as_deref()
                        && prev != cfg.schedule.task_name
                    {
                        let _ = schedule::remove_task_by_name(prev);
                    }
                    state.schedule_signature = Some(cfg.schedule.signature(
                        &exe,
                        &base_dir,
                        cfg.behavior.run_timeout_secs,
                    ));
                    state.installed_task_name = Some(cfg.schedule.task_name.clone());
                    save_state(&state_path, &state)?;
                    println!(
                        "Scheduled task '{}' installed on {} (daily at {}, first-boot catch-up={} after {}s).",
                        cfg.schedule.task_name,
                        schedule::platform_scheduler_name(),
                        cfg.schedule.time,
                        cfg.schedule.run_on_boot,
                        cfg.schedule.boot_delay_secs
                    );
                }
                ScheduleAction::Status => match schedule::query_task_summary(&cfg.schedule)? {
                    Some(summary) => println!("{summary}"),
                    None => println!(
                        "Scheduled task '{}' is not installed. Run `tiktok-streak schedule install`.",
                        cfg.schedule.task_name
                    ),
                },
                ScheduleAction::Remove => {
                    let mut removed_any = schedule::remove_task(&cfg.schedule)?;
                    if let Some(prev) = state.installed_task_name.as_deref()
                        && prev != cfg.schedule.task_name
                    {
                        removed_any |= schedule::remove_task_by_name(prev)?;
                    }
                    state.schedule_signature = None;
                    state.installed_task_name = None;
                    save_state(&state_path, &state)?;
                    if removed_any {
                        println!("Removed scheduled task '{}'.", cfg.schedule.task_name);
                    } else {
                        println!(
                            "Scheduled task '{}' was not installed.",
                            cfg.schedule.task_name
                        );
                    }
                    if cfg.schedule.enabled {
                        println!(
                            "Note: `schedule.enabled` is still true in config.toml; run `tiktok-streak config set schedule.enabled false` or the next run will reinstall it."
                        );
                    }
                }
            }
            Ok(ExitCode::SUCCESS)
        }

        Commands::Run {
            headed,
            force,
            only,
            message,
            verbose,
            no_schedule_sync,
            retry,
            log_file,
        } => {
            if let Some(ref flt) = only
                && flt.trim().trim_start_matches('@').is_empty()
            {
                return Err(anyhow!("`--only` filter cannot be empty"));
            }
            if let Some(ref msg) = message
                && msg.trim().is_empty()
            {
                return Err(anyhow!("`--message` cannot be empty"));
            }

            let lock = match RunLock::acquire(&base_dir) {
                Ok(l) => l,
                Err(LockError::AlreadyHeld) => {
                    println!("[SKIP] Another tiktok-streak process is already running.");
                    return Ok(ExitCode::SUCCESS);
                }
                Err(LockError::Io(err)) => return Err(err),
            };

            let mut log = Logger::new(log_file.as_deref());

            let cfg = match load_config(&config_path) {
                Ok(c) => c,
                Err(err) => {
                    log.error(&format!("{err:#}"));
                    return Ok(ExitCode::FAILURE);
                }
            };
            let mut state = match load_state(&state_path) {
                Ok(s) => s,
                Err(err) => {
                    let msg = format!("{err:#}");
                    log.error(&msg);
                    send_webhook(&cfg, &format!("⚠️ TikTokStreak: {msg}"), true, &mut log).await;
                    return Ok(ExitCode::FAILURE);
                }
            };

            if !no_schedule_sync {
                sync_schedule_if_needed(&cfg, &mut state, &state_path, &base_dir, &mut log, false);
            }

            if retry {
                let mut shutdown = ShutdownSignal::new();
                let outcome = run_with_retries(
                    &base_dir,
                    &config_path,
                    &state_path,
                    &profile_dir,
                    Some(lock),
                    verbose,
                    "RUN",
                    &mut log,
                    &mut shutdown,
                )
                .await;
                return Ok(match outcome {
                    CycleOutcome::Completed => ExitCode::SUCCESS,
                    CycleOutcome::Failed | CycleOutcome::Shutdown => ExitCode::FAILURE,
                });
            }

            let effective_headed = headed || !cfg.behavior.headless;
            let run_timeout = Duration::from_secs(cfg.behavior.run_timeout_secs);
            let run_future = execute_run(
                &cfg,
                &mut state,
                &state_path,
                &profile_dir,
                effective_headed,
                force,
                only.as_deref(),
                message.as_deref(),
                verbose,
                &mut log,
            );

            let mut shutdown = ShutdownSignal::new();
            tokio::select! {
                res = timeout(run_timeout, run_future) => {
                    match res {
                        Ok(Ok(code)) => Ok(code),
                        Ok(Err(err)) => {
                            let msg = format!("Run failed: {err:#}");
                            log.error(&msg);
                            send_webhook(&cfg, &format!("⚠️ TikTokStreak: {msg}"), true, &mut log).await;
                            Ok(ExitCode::FAILURE)
                        }
                        Err(_) => {
                            let msg = format!("Run aborted after global timeout ({}s)", run_timeout.as_secs());
                            log.error(&msg);
                            send_webhook(&cfg, &format!("⚠️ TikTokStreak: {msg}"), true, &mut log).await;
                            Ok(ExitCode::FAILURE)
                        }
                    }
                }
                _ = shutdown.wait() => {
                    log.error("Interrupted by shutdown signal — closing cleanly.");
                    Ok(ExitCode::FAILURE)
                }
            }
        }

        Commands::Daemon {
            no_startup_run,
            verbose,
            log_file,
        } => {
            cmd_daemon(
                &base_dir,
                &config_path,
                &state_path,
                &profile_dir,
                no_startup_run,
                verbose,
                log_file.as_deref(),
            )
            .await
        }
    }
}

/// Persistent signal listener created once per command so SIGTERM is never lost between selects.
struct ShutdownSignal {
    #[cfg(unix)]
    sigterm: Option<tokio::signal::unix::Signal>,
}

impl ShutdownSignal {
    fn new() -> Self {
        #[cfg(unix)]
        {
            use tokio::signal::unix::{SignalKind, signal};
            Self {
                sigterm: signal(SignalKind::terminate()).ok(),
            }
        }
        #[cfg(not(unix))]
        {
            Self {}
        }
    }

    async fn wait(&mut self) {
        #[cfg(unix)]
        {
            tokio::select! {
                _ = tokio::signal::ctrl_c() => {}
                _ = async {
                    if let Some(ref mut s) = self.sigterm {
                        if s.recv().await.is_none() {
                            std::future::pending::<()>().await;
                        }
                    } else {
                        std::future::pending::<()>().await;
                    }
                } => {}
            }
        }
        #[cfg(not(unix))]
        {
            let _ = tokio::signal::ctrl_c().await;
        }
    }
}

#[derive(Debug, PartialEq, Eq)]
enum CycleOutcome {
    Completed,
    Failed,
    Shutdown,
}

/// Computes the exact local `DateTime` of the next occurrence of `HH:MM:00` strictly after `now`.
fn next_run_datetime(
    now: chrono::DateTime<chrono::Local>,
    hour: u8,
    minute: u8,
) -> chrono::DateTime<chrono::Local> {
    use chrono::{Duration as ChronoDuration, LocalResult, NaiveTime, TimeZone};
    let target_time =
        NaiveTime::from_hms_opt(u32::from(hour), u32::from(minute), 0).unwrap_or(NaiveTime::MIN);

    let resolve_day = |date: chrono::NaiveDate| -> Option<chrono::DateTime<chrono::Local>> {
        let naive = date.and_time(target_time);
        match chrono::Local.from_local_datetime(&naive) {
            LocalResult::Single(dt) => Some(dt),
            LocalResult::Ambiguous(a, _) => Some(a),
            LocalResult::None => {
                // DST spring-forward gap: advance 1 hour so the run still happens that day
                match chrono::Local.from_local_datetime(&(naive + ChronoDuration::hours(1))) {
                    LocalResult::Single(dt) => Some(dt),
                    LocalResult::Ambiguous(a, _) => Some(a),
                    LocalResult::None => None,
                }
            }
        }
    };

    let today = now.date_naive();
    resolve_day(today)
        .filter(|&dt| dt > now)
        .or_else(|| resolve_day(today + ChronoDuration::days(1)))
        .unwrap_or_else(|| now + ChronoDuration::hours(24))
}

/// Computes the remaining wall-clock duration until `target_dt`, returning `None` if already reached.
fn remaining_until(
    now: chrono::DateTime<chrono::Local>,
    target_dt: chrono::DateTime<chrono::Local>,
) -> Option<Duration> {
    if now >= target_dt {
        return None;
    }
    let millis = (target_dt - now).num_milliseconds().max(1) as u64;
    Some(Duration::from_millis(millis))
}

/// Runs today's sends, retrying per `schedule.retry_count`. Used by the daemon and by scheduled
/// runs, because Task Scheduler, launchd and cron don't rerun a program that exits with an error.
#[allow(clippy::too_many_arguments)]
async fn run_with_retries(
    base_dir: &Path,
    config_path: &Path,
    state_path: &Path,
    profile_dir: &Path,
    mut initial_lock: Option<RunLock>,
    verbose: bool,
    tag: &str,
    log: &mut Logger,
    shutdown: &mut ShutdownSignal,
) -> CycleOutcome {
    log.rotate_if_needed();
    let initial_cfg = match load_config(config_path) {
        Ok(c) => c,
        Err(err) => {
            log.error(&format!("[{tag}] Config error: {err:#}"));
            return CycleOutcome::Failed;
        }
    };

    let mut max_attempts = u32::from(initial_cfg.schedule.retry_count) + 1;
    let mut attempt = 1u32;

    while attempt <= max_attempts {
        let cfg = match load_config(config_path) {
            Ok(c) => {
                max_attempts = u32::from(c.schedule.retry_count) + 1;
                c
            }
            Err(err) => {
                log.error(&format!("[{tag}] Config error: {err:#}"));
                return CycleOutcome::Failed;
            }
        };
        let retry_wait = Duration::from_secs(u64::from(cfg.schedule.retry_interval_mins) * 60);

        let lock = match initial_lock.take() {
            Some(l) => l,
            None => match RunLock::acquire(base_dir) {
                Ok(l) => l,
                Err(LockError::AlreadyHeld) if attempt == 1 => {
                    log.info(&format!(
                        "[{tag}] Another tiktok-streak process is active; skipping cycle."
                    ));
                    return CycleOutcome::Completed;
                }
                Err(LockError::AlreadyHeld) => {
                    log.info(&format!(
                        "[{tag}] Attempt {attempt}/{max_attempts}: another tiktok-streak process holds the lock."
                    ));
                    if attempt < max_attempts {
                        log.info(&format!(
                            "[{tag}] Retrying in {}m...",
                            cfg.schedule.retry_interval_mins
                        ));
                        tokio::select! {
                            _ = sleep(retry_wait) => {}
                            _ = shutdown.wait() => {
                                log.info(&format!("[{tag}] Shutdown signal received during retry backoff."));
                                return CycleOutcome::Shutdown;
                            }
                        }
                        attempt += 1;
                        continue;
                    }
                    return CycleOutcome::Failed;
                }
                Err(LockError::Io(err)) => {
                    log.error(&format!("[{tag}] Lock error: {err:#}"));
                    return CycleOutcome::Failed;
                }
            },
        };

        let mut state = match load_state(state_path) {
            Ok(s) => s,
            Err(err) => {
                let msg = format!("{err:#}");
                log.error(&msg);
                send_webhook(&cfg, &format!("⚠️ TikTokStreak: {msg}"), true, log).await;
                return CycleOutcome::Failed;
            }
        };

        let run_timeout = Duration::from_secs(cfg.behavior.run_timeout_secs);
        let effective_headed = !cfg.behavior.headless;
        let run_future = execute_run(
            &cfg,
            &mut state,
            state_path,
            profile_dir,
            effective_headed,
            false,
            None,
            None,
            verbose,
            log,
        );

        let outcome = tokio::select! {
            res = timeout(run_timeout, run_future) => {
                match res {
                    Ok(Ok(code)) if code == ExitCode::SUCCESS => CycleOutcome::Completed,
                    Ok(Ok(_)) => CycleOutcome::Failed,
                    Ok(Err(err)) => {
                        let msg = format!("Run failed: {err:#}");
                        log.error(&msg);
                        send_webhook(&cfg, &format!("⚠️ TikTokStreak: {msg}"), true, log).await;
                        CycleOutcome::Failed
                    }
                    Err(_) => {
                        let msg = format!("Run aborted after global timeout ({}s)", run_timeout.as_secs());
                        log.error(&msg);
                        send_webhook(&cfg, &format!("⚠️ TikTokStreak: {msg}"), true, log).await;
                        CycleOutcome::Failed
                    }
                }
            }
            _ = shutdown.wait() => {
                log.info(&format!("[{tag}] Shutdown signal received during run."));
                CycleOutcome::Shutdown
            }
        };

        match outcome {
            CycleOutcome::Completed | CycleOutcome::Shutdown => return outcome,
            CycleOutcome::Failed => {}
        }

        if attempt < max_attempts {
            log.info(&format!(
                "[{tag}] Attempt {attempt}/{max_attempts} failed; retrying in {}m...",
                cfg.schedule.retry_interval_mins
            ));
            drop(lock);
            tokio::select! {
                _ = sleep(retry_wait) => {}
                _ = shutdown.wait() => {
                    log.info(&format!("[{tag}] Shutdown signal received during retry backoff."));
                    return CycleOutcome::Shutdown;
                }
            }
        }
        attempt += 1;
    }
    CycleOutcome::Failed
}

async fn cmd_daemon(
    base_dir: &Path,
    config_path: &Path,
    state_path: &Path,
    profile_dir: &Path,
    no_startup_run: bool,
    verbose: bool,
    log_file: Option<&Path>,
) -> Result<ExitCode> {
    let mut log = Logger::new(log_file);
    let mut shutdown = ShutdownSignal::new();
    let initial_cfg = load_config(config_path)?;
    let mut last_valid_hhmm = initial_cfg.schedule.parse_hh_mm()?;

    log.info(&format!(
        "[DAEMON] Started (dir={}, schedule={}, run_on_boot={}).",
        base_dir.display(),
        initial_cfg.schedule.time,
        initial_cfg.schedule.run_on_boot
    ));

    if !no_startup_run
        && initial_cfg.schedule.run_on_boot
        && run_with_retries(
            base_dir,
            config_path,
            state_path,
            profile_dir,
            None,
            verbose,
            "DAEMON",
            &mut log,
            &mut shutdown,
        )
        .await
            == CycleOutcome::Shutdown
    {
        return Ok(ExitCode::SUCCESS);
    }

    let mut warned_bad_cfg = false;
    loop {
        match load_config(config_path).and_then(|c| c.schedule.parse_hh_mm()) {
            Ok(hhmm) => {
                if hhmm != last_valid_hhmm {
                    log.info(&format!(
                        "[DAEMON] Picked up updated schedule time {:02}:{:02}.",
                        hhmm.0, hhmm.1
                    ));
                    last_valid_hhmm = hhmm;
                }
                warned_bad_cfg = false;
            }
            Err(err) => {
                if !warned_bad_cfg {
                    log.error(&format!(
                        "[DAEMON] Config reload error ({err:#}); keeping {:02}:{:02}.",
                        last_valid_hhmm.0, last_valid_hhmm.1
                    ));
                    warned_bad_cfg = true;
                }
            }
        }

        let (hour, minute) = last_valid_hhmm;
        let target_dt = next_run_datetime(chrono::Local::now(), hour, minute);
        let total_wait = remaining_until(chrono::Local::now(), target_dt).unwrap_or(Duration::ZERO);
        log.info(&format!(
            "[DAEMON] Next run scheduled for {:02}:{:02} local time (sleeping {}m {}s).",
            hour,
            minute,
            total_wait.as_secs() / 60,
            total_wait.as_secs() % 60
        ));

        // Sleep in bounded 60s chunks against fixed `target_dt` so timer jitter, host suspend,
        // or NTP forward jumps never roll over and skip today's run, while config edits apply quickly.
        let mut target_changed = false;
        while let Some(remaining) = remaining_until(chrono::Local::now(), target_dt) {
            let chunk = if remaining <= Duration::from_secs(60) {
                remaining + Duration::from_secs(1)
            } else {
                Duration::from_secs(60)
            };
            tokio::select! {
                _ = sleep(chunk) => {}
                _ = shutdown.wait() => {
                    log.info("[DAEMON] Shutting down cleanly.");
                    return Ok(ExitCode::SUCCESS);
                }
            }
            if remaining > Duration::from_secs(60)
                && let Ok(hhmm) = load_config(config_path).and_then(|c| c.schedule.parse_hh_mm())
                && hhmm != last_valid_hhmm
            {
                target_changed = true;
                break;
            }
        }

        if target_changed {
            continue;
        }

        if run_with_retries(
            base_dir,
            config_path,
            state_path,
            profile_dir,
            None,
            verbose,
            "DAEMON",
            &mut log,
            &mut shutdown,
        )
        .await
            == CycleOutcome::Shutdown
        {
            return Ok(ExitCode::SUCCESS);
        }
    }
}

/// Splits an editor command string (e.g. `code --wait` or `"C:\Program Files\...\code.exe" --wait`)
/// into `(program, args)` without invoking a shell.
fn parse_editor_command(raw: &str) -> Result<(String, Vec<String>)> {
    let mut parts = Vec::new();
    let mut cur = String::new();
    let mut quote: Option<char> = None;

    for ch in raw.chars() {
        match quote {
            Some(q) if ch == q => quote = None,
            Some(_) => cur.push(ch),
            None if ch == '"' || ch == '\'' => quote = Some(ch),
            None if ch.is_whitespace() => {
                if !cur.is_empty() {
                    parts.push(std::mem::take(&mut cur));
                }
            }
            None => cur.push(ch),
        }
    }
    if quote.is_some() {
        return Err(anyhow!("Unclosed quote in editor command: {raw:?}"));
    }
    if !cur.is_empty() {
        parts.push(cur);
    }
    if parts.is_empty() {
        return Err(anyhow!("Empty editor command"));
    }
    let prog = parts.remove(0);
    Ok((prog, parts))
}

fn resolve_editor_command() -> Result<(String, Vec<String>)> {
    let env_val = std::env::var("VISUAL")
        .ok()
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
        .or_else(|| {
            std::env::var("EDITOR")
                .ok()
                .map(|s| s.trim().to_string())
                .filter(|s| !s.is_empty())
        });

    if let Some(cmd) = env_val {
        return parse_editor_command(&cmd);
    }
    if cfg!(target_os = "windows") {
        Ok(("notepad.exe".to_string(), Vec::new()))
    } else if cfg!(target_os = "macos")
        && std::env::var_os("SSH_CONNECTION").is_none()
        && std::env::var_os("SSH_TTY").is_none()
    {
        Ok((
            "open".to_string(),
            vec!["-W".to_string(), "-n".to_string(), "-t".to_string()],
        ))
    } else {
        Ok(("vi".to_string(), Vec::new()))
    }
}

fn cmd_config(
    action: ConfigAction,
    base_dir: &Path,
    config_path: &Path,
    state_path: &Path,
) -> Result<ExitCode> {
    match action {
        ConfigAction::Init { force } => {
            let _lock = RunLock::acquire_anyhow(base_dir)?;
            if config_path.exists() && !force {
                return Err(anyhow!(
                    "{} already exists. Pass --force to overwrite.",
                    config_path.display()
                ));
            }
            let cfg = Config::default();
            save_config(config_path, &cfg)?;
            println!("Created starter config at {}", config_path.display());
            Ok(ExitCode::SUCCESS)
        }
        ConfigAction::Validate => {
            let cfg = load_config(config_path)?;
            println!(
                "Config valid ({}): {} target(s), schedule={} @ {}.",
                config_path.display(),
                cfg.targets.len(),
                if cfg.schedule.enabled {
                    "enabled"
                } else {
                    "disabled"
                },
                cfg.schedule.time
            );
            Ok(ExitCode::SUCCESS)
        }
        ConfigAction::Show => {
            let cfg = load_config(config_path)?;
            println!("Config file : {}", config_path.display());
            println!("message     : {:?}", cfg.message);
            println!(
                "randomize   : {} ({} pool entries)",
                cfg.randomize,
                cfg.random_messages.len()
            );
            println!("\n[schedule]");
            println!("  enabled             = {}", cfg.schedule.enabled);
            println!("  time                = {}", cfg.schedule.time);
            println!("  run_on_boot         = {}", cfg.schedule.run_on_boot);
            println!("  boot_delay_secs     = {}", cfg.schedule.boot_delay_secs);
            println!("  retry_count         = {}", cfg.schedule.retry_count);
            println!(
                "  retry_interval_mins = {}",
                cfg.schedule.retry_interval_mins
            );
            println!("  wake_to_run         = {}", cfg.schedule.wake_to_run);
            println!("  task_name           = {}", cfg.schedule.task_name);
            println!("\n[behavior]");
            println!("  headless            = {}", cfg.behavior.headless);
            println!("  block_media         = {}", cfg.behavior.block_media);
            println!("  verify_delivery     = {}", cfg.behavior.verify_delivery);
            println!("  settle_ms           = {}", cfg.behavior.settle_ms);
            println!("  pacing_ms           = {}", cfg.behavior.pacing_ms);
            println!("  max_retries         = {}", cfg.behavior.max_retries);
            println!("  run_timeout_secs    = {}", cfg.behavior.run_timeout_secs);
            println!(
                "  browser_path        = {}",
                cfg.behavior.browser_path.as_deref().unwrap_or("(auto)")
            );
            println!("\n[notifications]");
            println!(
                "  webhook_url         = {}",
                redact_webhook_url(&cfg.notifications.webhook_url)
            );
            println!(
                "  notify_on_success   = {}",
                cfg.notifications.notify_on_success
            );
            println!(
                "  notify_on_failure   = {}",
                cfg.notifications.notify_on_failure
            );
            println!("  mention             = {:?}", cfg.notifications.mention);
            println!("\nTargets ({}):", cfg.targets.len());
            for t in &cfg.targets {
                let kind = if t.is_group { "group" } else { "dm" };
                let state_tag = if t.enabled { "on" } else { "off" };
                let days = if t.days.is_empty() {
                    "daily".to_string()
                } else {
                    t.days.join(",")
                };
                let msg = t.message.as_deref().unwrap_or("(default)");
                println!(
                    "  - [{kind}|{state_tag}|p={}] {} | msg={msg} | {days}",
                    t.priority, t.label
                );
            }
            Ok(ExitCode::SUCCESS)
        }
        ConfigAction::Set { key, value } => {
            let _lock = RunLock::acquire_anyhow(base_dir)?;
            let mut cfg = load_or_default_config(config_path)?;
            let schedule_changed = cfg.set_key(&key, &value)?;
            save_config(config_path, &cfg)?;
            let display_val = if key.to_ascii_lowercase().contains("webhook_url") {
                redact_webhook_url(&value)
            } else {
                value
            };
            println!("Updated {key} = {display_val}");
            if schedule_changed {
                let mut state = load_state(state_path)?;
                let mut log = Logger::new(None);
                sync_schedule_if_needed(&cfg, &mut state, state_path, base_dir, &mut log, true);
            }
            Ok(ExitCode::SUCCESS)
        }
        ConfigAction::Edit => {
            struct TempFileGuard(Option<PathBuf>);
            impl Drop for TempFileGuard {
                fn drop(&mut self) {
                    if let Some(p) = self.0.take() {
                        let _ = std::fs::remove_file(p);
                    }
                }
            }

            // Edit a temporary copy (with .toml extension for syntax highlighting) so invalid syntax
            // never leaves a broken config.toml on disk.
            let tmp_edit = base_dir.join(format!("config.tmp.{}.toml", std::process::id()));
            let original_bytes = if config_path.exists() {
                let bytes = std::fs::read(config_path).with_context(|| {
                    format!("Failed reading {} for editing", config_path.display())
                })?;
                save_config_text(&tmp_edit, &bytes)?;
                Some(bytes)
            } else {
                save_config(&tmp_edit, &Config::default())?;
                None
            };
            let mut guard = TempFileGuard(Some(tmp_edit.clone()));

            let (prog, args) = resolve_editor_command()?;
            let status = std::process::Command::new(&prog)
                .args(&args)
                .arg(&tmp_edit)
                .status()
                .with_context(|| format!("Failed launching editor {prog:?}"))?;
            if !status.success() {
                return Err(anyhow!(
                    "Editor exited with status {status}; config unchanged"
                ));
            }

            let cfg = load_config(&tmp_edit)
                .context("Edited config failed validation; original config.toml left untouched")?;

            let _lock = RunLock::acquire_anyhow(base_dir)?;
            let current_bytes = if config_path.exists() {
                Some(std::fs::read(config_path).with_context(|| {
                    format!("Failed re-reading {} before save", config_path.display())
                })?)
            } else {
                None
            };
            if current_bytes != original_bytes {
                guard.0 = None;
                return Err(anyhow!(
                    "config.toml was modified by another command while your editor was open, so it was left alone. Your edit is in {}",
                    tmp_edit.display()
                ));
            }
            let edited = std::fs::read(&tmp_edit)
                .with_context(|| format!("Failed reading {}", tmp_edit.display()))?;
            save_config_text(config_path, &edited)?;
            drop(guard);
            println!("Config validated & saved ({} targets).", cfg.targets.len());

            let mut state = load_state(state_path)?;
            let mut log = Logger::new(None);
            sync_schedule_if_needed(&cfg, &mut state, state_path, base_dir, &mut log, true);
            Ok(ExitCode::SUCCESS)
        }
    }
}

fn select_matching_indices(
    targets: &[Target],
    query: &str,
    allow_multiple: bool,
    supports_all_flag: bool,
) -> Result<Vec<usize>> {
    let cleaned = query.trim().trim_start_matches('@');
    if cleaned.is_empty() {
        return Err(anyhow!(
            "Refusing to match an empty query. Specify a friend/group label or ID."
        ));
    }

    let hint = if supports_all_flag {
        "Pass an immutable ID or `--all`."
    } else {
        "Pass a more specific label or immutable ID."
    };

    let exact: Vec<usize> = targets
        .iter()
        .enumerate()
        .filter(|(_, t)| t.matches_exact(query))
        .map(|(i, _)| i)
        .collect();
    if !exact.is_empty() {
        if exact.len() > 1 && !allow_multiple {
            let names = exact
                .iter()
                .map(|&i| format!("\"{}\" ({})", targets[i].label, targets[i].state_key()))
                .collect::<Vec<_>>()
                .join(", ");
            return Err(anyhow!(
                "Query {query:?} matched {} identical targets ({names}). {hint}",
                exact.len()
            ));
        }
        return Ok(exact);
    }

    let partial: Vec<usize> = targets
        .iter()
        .enumerate()
        .filter(|(_, t)| t.matches_filter(query))
        .map(|(i, _)| i)
        .collect();

    if partial.is_empty() {
        return Err(anyhow!("No target matched {query:?} in config.toml"));
    }
    if partial.len() > 1 && !allow_multiple {
        let names = partial
            .iter()
            .map(|&i| format!("\"{}\"", targets[i].label))
            .collect::<Vec<_>>()
            .join(", ");
        let p_hint = if supports_all_flag {
            "Pass a more specific name/ID or `--all`."
        } else {
            "Pass a more specific name or immutable ID."
        };
        return Err(anyhow!(
            "Query {query:?} matched {} targets ({names}). {p_hint}",
            partial.len()
        ));
    }
    Ok(partial)
}

fn clear_profile(profile_dir: &Path) -> Result<()> {
    if profile_dir.exists() {
        std::fs::remove_dir_all(profile_dir)
            .with_context(|| format!("Failed to remove {}", profile_dir.display()))?;
        println!("Cleared saved browser session ({}).", profile_dir.display());
    } else {
        println!("No saved browser session found.");
    }
    Ok(())
}

async fn cmd_login(
    base_dir: &Path,
    config_path: &Path,
    state_path: &Path,
    profile_dir: &Path,
) -> Result<ExitCode> {
    let cfg = load_or_default_config(config_path)?;
    println!("Opening browser at https://www.tiktok.com ...");
    println!(
        "Sign in manually (complete any 2FA / verification). Window closes automatically once logged in."
    );

    let mut browser = BrowserSession::launch(
        profile_dir,
        false,
        cfg.behavior.browser_path.as_deref(),
        false,
    )
    .await?;

    let login_res: Result<(bool, Option<String>)> = async {
        // An old session cookie proves nothing (it may be dead or stuck behind a CAPTCHA), so open
        // the inbox and wait until it loads or a new sign-in replaces the cookie.
        let old_session = browser.tiktok_session().await.unwrap_or(None);
        browser
            .navigate(if old_session.is_some() {
                "https://www.tiktok.com/messages?lang=en"
            } else {
                "https://www.tiktok.com/login"
            })
            .await?;
        let deadline = Instant::now() + Duration::from_secs(300);
        let mut logged_in = false;
        while Instant::now() < deadline {
            if browser.is_browser_exited() {
                break;
            }
            tokio::select! {
                _ = tokio::signal::ctrl_c() => {
                    return Ok((false, None));
                }
                _ = sleep(Duration::from_millis(800)) => {
                    let session = browser.tiktok_session().await.unwrap_or(None);
                    if session.is_some()
                        && (session != old_session
                            || tiktok::inbox_is_open(&mut browser).await.unwrap_or(false))
                    {
                        sleep(Duration::from_millis(1200)).await;
                        logged_in = true;
                        break;
                    }
                }
            }
        }
        let handle = if logged_in {
            tiktok::get_logged_in_handle(&mut browser)
                .await
                .ok()
                .flatten()
        } else {
            None
        };
        Ok((logged_in, handle))
    }
    .await;

    browser.close(true).await;
    let (logged_in, handle) = login_res?;

    if logged_in {
        if let Some(h) = handle {
            println!(
                "Logged in as @{h}! Session saved to {}",
                profile_dir.display()
            );
        } else {
            println!("Login detected! Session saved to {}", profile_dir.display());
        }
        if !cfg.targets.is_empty() {
            match load_state(state_path) {
                Ok(mut state) => {
                    let mut log = Logger::new(None);
                    sync_schedule_if_needed(&cfg, &mut state, state_path, base_dir, &mut log, true);
                }
                Err(err) => {
                    eprintln!(
                        "[SCHEDULE] Skipped schedule sync because state.json could not be read: {err:#}"
                    );
                }
            }
        }
        Ok(ExitCode::SUCCESS)
    } else {
        eprintln!("Login did not complete.");
        Ok(ExitCode::FAILURE)
    }
}

fn sync_schedule_if_needed(
    cfg: &Config,
    state: &mut State,
    state_path: &Path,
    base_dir: &Path,
    log: &mut Logger,
    force_remove_when_disabled: bool,
) {
    if !cfg.schedule.enabled {
        let target_to_remove = state.installed_task_name.clone().or_else(|| {
            if force_remove_when_disabled {
                Some(cfg.schedule.task_name.clone())
            } else {
                None
            }
        });
        if let Some(prev_name) = target_to_remove {
            let self_unload = schedule::running_as_scheduled_task_for(&prev_name);
            if self_unload {
                // On macOS, unloading our own LaunchAgent terminates this process, so clear state
                // and write the log entry before calling launchctl bootout.
                log.info(&format!(
                    "[SCHEDULE] Removing disabled {} task '{prev_name}'.",
                    schedule::platform_scheduler_name()
                ));
                state.schedule_signature = None;
                state.installed_task_name = None;
                let _ = save_state(state_path, state);
            }
            match schedule::remove_task_by_name(&prev_name) {
                Ok(removed) => {
                    if removed && !self_unload {
                        log.info(&format!(
                            "[SCHEDULE] Removed disabled {} task '{prev_name}'.",
                            schedule::platform_scheduler_name()
                        ));
                    }
                    if !self_unload {
                        state.schedule_signature = None;
                        state.installed_task_name = None;
                        let _ = save_state(state_path, state);
                    }
                }
                Err(err) => {
                    if self_unload {
                        state.installed_task_name = Some(prev_name.clone());
                        let _ = save_state(state_path, state);
                    }
                    // Keep installed_task_name intact so future runs retry removal
                    log.error(&format!(
                        "[SCHEDULE] Failed removing disabled task '{prev_name}': {err:#}"
                    ));
                }
            }
        }
        return;
    }

    let Ok(exe) = std::env::current_exe() else {
        return;
    };
    let expected_sig = cfg
        .schedule
        .signature(&exe, base_dir, cfg.behavior.run_timeout_secs);

    if state.schedule_signature.as_deref() == Some(expected_sig.as_str()) {
        return;
    }

    let active_task = state
        .installed_task_name
        .as_deref()
        .unwrap_or(&cfg.schedule.task_name);
    if schedule::running_as_scheduled_task_for(&cfg.schedule.task_name)
        || schedule::running_as_scheduled_task_for(active_task)
    {
        log.info(
            "[SCHEDULE] Settings changed. Run `tiktok-streak schedule install` once to apply them to the scheduled task.",
        );
        return;
    }

    // Install new task BEFORE removing any renamed previous task so failure never strands the user unscheduled.
    match schedule::install_task(&cfg.schedule, &exe, base_dir, cfg.behavior.run_timeout_secs) {
        Ok(()) => {
            if let Some(prev_name) = state.installed_task_name.as_deref()
                && prev_name != cfg.schedule.task_name
            {
                let _ = schedule::remove_task_by_name(prev_name);
            }
            state.schedule_signature = Some(expected_sig);
            state.installed_task_name = Some(cfg.schedule.task_name.clone());
            let _ = save_state(state_path, state);
            log.info(&format!(
                "[SCHEDULE] Auto-configured {} task '{}' (daily {}, boot_catchup={} [{}s]).",
                schedule::platform_scheduler_name(),
                cfg.schedule.task_name,
                cfg.schedule.time,
                cfg.schedule.run_on_boot,
                cfg.schedule.boot_delay_secs
            ));
        }
        Err(err) => {
            log.error(&format!(
                "[SCHEDULE] Could not auto-configure task '{}': {err:#}",
                cfg.schedule.task_name
            ));
        }
    }
}

/// Keeps `state.json` truthful about sends while a run is going on. A send goes on record as
/// unconfirmed before it is clicked, so a crash, timeout or failed check can't lead to a duplicate.
struct SendLedger<'a> {
    state: &'a mut State,
    path: &'a Path,
    /// Records as they were before this run, put back when TikTok says a message was not sent.
    before: BTreeMap<String, Option<SentRecord>>,
    /// Sends clicked in this run without a result yet, as state key -> (label, click_time).
    clicked: BTreeMap<String, (String, String)>,
}

impl<'a> SendLedger<'a> {
    fn new(state: &'a mut State, path: &'a Path) -> Self {
        Self {
            state,
            path,
            before: BTreeMap::new(),
            clicked: BTreeMap::new(),
        }
    }

    /// The send button is about to be clicked. On an error it must not be, and all in-memory
    /// mutations are rolled back so callers never treat an unclicked target as unconfirmed.
    fn sending(&mut self, target: &Target, message: &str, anchors: Vec<String>) -> Result<()> {
        let key = target.state_key();
        let (date, time) = local_now_parts();
        // A `--force` resend must not make a target due again that already got today's message
        if let Some(rec) = self.state.sent.get(&key)
            && rec.confirmed
            && rec.date == date
        {
            self.clicked.insert(key, (target.label.clone(), time));
            return Ok(());
        }
        let had_before = self.before.contains_key(&key);
        let prev = self.state.sent.insert(
            key.clone(),
            SentRecord {
                label: target.label.clone(),
                date: date.clone(),
                time: time.clone(),
                message: message.to_string(),
                confirmed: false,
                anchors,
            },
        );
        // If replacing a same-day unconfirmed record from an earlier run, `recheckSent` already
        // proved that earlier send was absent; don't resurrect it if this send is rejected.
        let restore_on_not_sent = match &prev {
            Some(r) if !r.confirmed && r.date == date => None,
            _ => prev.clone(),
        };
        if !had_before {
            self.before.insert(key.clone(), restore_on_not_sent);
        }
        if let Err(err) = save_state(self.path, self.state).context("Stopped before sending") {
            match prev {
                Some(p) => {
                    self.state.sent.insert(key.clone(), p);
                }
                None => {
                    self.state.sent.remove(&key);
                }
            }
            if !had_before {
                self.before.remove(&key);
            }
            return Err(err);
        }
        self.clicked.insert(key, (target.label.clone(), time));
        Ok(())
    }

    /// The message was seen in the chat. Pass `flush = false` inside a batch result loop and call
    /// `flush()` once afterwards to avoid redundant fsyncs.
    fn confirmed(&mut self, target: &Target, message: &str, flush: bool) -> Result<()> {
        let key = target.state_key();
        let click_time = self.clicked.remove(&key).map(|(_, t)| t);
        if let Some(rec) = self.state.sent.get_mut(&key) {
            if rec.confirmed {
                // `--force` resend of a target already confirmed today: refresh click time & message.
                // Keep rec.date from the click day so confirming past midnight never skips tomorrow.
                if let Some(t) = click_time {
                    rec.time = t;
                }
                rec.message = message.to_string();
            } else {
                rec.confirmed = true;
            }
            rec.anchors.clear();
        }
        if flush {
            save_state(self.path, self.state)?;
        }
        Ok(())
    }

    /// Sends of this run that are still not confirmed.
    fn unconfirmed(&self) -> Vec<&str> {
        self.clicked.values().map(|(l, _)| l.as_str()).collect()
    }

    /// Whether this specific target was sent in this run and is still unconfirmed.
    fn is_unconfirmed(&self, target: &Target) -> bool {
        self.clicked.contains_key(&target.state_key())
    }

    /// The message certainly did not go out, so the target is due again.
    fn not_sent(&mut self, target: &Target, flush: bool) -> Result<()> {
        let key = target.state_key();
        self.clicked.remove(&key);
        match self.before.remove(&key) {
            Some(Some(prev)) => {
                self.state.sent.insert(key, prev);
            }
            Some(None) => {
                self.state.sent.remove(&key);
            }
            None => return Ok(()),
        }
        if flush {
            save_state(self.path, self.state)?;
        }
        Ok(())
    }

    fn flush(&self) -> Result<()> {
        save_state(self.path, self.state)
    }
}

/// What to look for in the chat before sending, when an earlier run today sent without confirmation.
fn recheck_for(state: &State, target: &Target, today: &str) -> Option<tiktok::Recheck> {
    state
        .sent
        .get(&target.state_key())
        .filter(|r| r.date == today && !r.confirmed)
        .map(|r| tiktok::Recheck {
            message: r.message.clone(),
            anchors: r.anchors.clone(),
        })
}

fn unconfirmed_note(reason: &str) -> String {
    format!("may have been sent, not confirmed: {reason}")
}

#[allow(clippy::too_many_arguments)]
async fn execute_run(
    cfg: &Config,
    state: &mut State,
    state_path: &Path,
    profile_dir: &Path,
    headed: bool,
    force: bool,
    only: Option<&str>,
    message_override: Option<&str>,
    verbose: bool,
    log: &mut Logger,
) -> Result<ExitCode> {
    let t_total = Instant::now();
    // Single clock snapshot avoids midnight date/weekday/ordinal skew.
    let snap = local_snapshot();
    let run_date = snap.date;
    let weekday = snap.weekday;
    let day_seed = snap.ordinal;

    let mut due = Vec::new();
    let mut skipped_sent = 0usize;
    let mut skipped_offday = 0usize;
    let mut skip_notes: Vec<String> = Vec::new();

    for t in &cfg.targets {
        if !t.enabled {
            continue;
        }
        if let Some(flt) = only
            && !t.matches_filter(flt)
        {
            continue;
        }
        if !force && !t.is_scheduled_for_weekday(weekday) {
            skipped_offday += 1;
            if verbose {
                skip_notes.push(format!("[SKIP] {} (not scheduled on {weekday})", t.label));
            }
            continue;
        }
        let key = t.state_key();
        match state.sent.get(&key) {
            Some(r) if !force && r.confirmed && r.date == run_date => {
                skipped_sent += 1;
                skip_notes.push(format!(
                    "[SKIP] {} (already sent today at {})",
                    t.label, r.time
                ));
            }
            _ => due.push(t.clone()),
        }
    }

    let skipped = skipped_sent + skipped_offday;
    due.sort_by_key(|t| t.priority);

    if due.is_empty() {
        if skipped > 0 {
            // Print to stdout only so hourly catch-up skips don't overwrite/spam last-run.log.
            for line in &skip_notes {
                println!("{line}");
            }
            println!(
                "No targets due today ({run_date}: {skipped_sent} already sent, {skipped_offday} off-day). Use --force to override."
            );
            return Ok(ExitCode::SUCCESS);
        }
        log.error("No matching enabled targets in config.toml");
        return Ok(ExitCode::FAILURE);
    }

    for line in &skip_notes {
        log.info(line);
    }

    // Without a writable state.json a retry would send everything again, so find out before sending
    save_state(state_path, state)?;

    let t_chrome = Instant::now();
    let mut browser = BrowserSession::launch(
        profile_dir,
        !headed,
        cfg.behavior.browser_path.as_deref(),
        !headed && cfg.behavior.block_media,
    )
    .await?;
    let chrome_ms = t_chrome.elapsed().as_millis();

    struct SessionOutcome {
        sent_ok: usize,
        failures: Vec<(String, String)>,
        inbox_ms: u128,
        dispatch_ms: u64,
        settle_ms: u64,
        verify_ms: u64,
    }

    let session_res: Result<SessionOutcome> = async {
        if !browser
            .has_tiktok_session()
            .await
            .context("Failed checking TikTok session cookie via CDP")?
        {
            return Err(anyhow!(
                "No TikTok session cookie found. Run `tiktok-streak login` first."
            ));
        }

        let mut sent_ok = 0usize;
        let mut failures: Vec<(String, String)> = Vec::new();
        let mut fallback_indices: Vec<(usize, String)> = Vec::new();

        let rechecks: Vec<Option<tiktok::Recheck>> = due
            .iter()
            .map(|t| {
                if force {
                    None
                } else {
                    recheck_for(state, t, &run_date)
                }
            })
            .collect();
        let mut ledger = SendLedger::new(state, state_path);
        let mut specs: Vec<tiktok::BatchTargetSpec> = Vec::with_capacity(due.len());
        let mut messages: Vec<String> = Vec::with_capacity(due.len());
        for (idx, t) in due.iter().enumerate() {
            let msg = pick_message(cfg, t, message_override, idx, day_seed);
            if let Some(cid) = t.conversation_id.as_deref().filter(|s| !s.is_empty()) {
                specs.push(tiktok::BatchTargetSpec {
                    idx,
                    cid: cid.to_string(),
                    message: msg.clone(),
                    recheck: rechecks[idx].clone(),
                });
            } else {
                fallback_indices.push((idx, msg.clone()));
            }
            messages.push(msg);
        }

        // Pre-warm target #1's chat pane in parallel with inbox hydration via `?u=<first_uid>`
        // only when target #1 is a DM whose conversation_id actually belongs to that user_id.
        let (preload_cid, preload_uid) = specs
            .first()
            .and_then(|first| {
                let t = due.get(first.idx)?;
                if t.is_group {
                    return None;
                }
                let uid = t
                    .user_id
                    .as_deref()
                    .filter(|u| config::is_valid_numeric_id(u))?;
                if !first.cid.split(':').any(|part| part == uid) {
                    return None;
                }
                Some((Some(first.cid.as_str()), Some(uid)))
            })
            .unwrap_or((None, None));

        let inbox_ms = if !specs.is_empty() {
            let t_inbox = Instant::now();
            tiktok::open_messages_inbox(&mut browser, preload_uid, verbose).await?;
            t_inbox.elapsed().as_millis()
        } else {
            0
        };

        let mut dispatch_total_ms = 0u64;
        let mut settle_total_ms = 0u64;
        let mut verify_total_ms = 0u64;
        let mut auth_aborted = false;

        if !specs.is_empty() {
            let batch = tiktok::run_sidebar_batch(
                &mut browser,
                &specs,
                preload_cid,
                preload_uid,
                cfg.behavior.pacing_ms,
                cfg.behavior.settle_ms,
                cfg.behavior.verify_delivery,
                cfg.behavior.max_retries,
                Duration::from_secs(cfg.behavior.run_timeout_secs)
                    .saturating_sub(t_total.elapsed()),
                &mut |idx, anchors| {
                    if let (Some(target), Some(msg)) = (due.get(idx), messages.get(idx)) {
                        ledger.sending(target, msg, anchors)?;
                    }
                    Ok(())
                },
            )
            .await;
            let batch = match batch {
                Ok(batch) => batch,
                Err(err) => {
                    let pending = ledger.unconfirmed();
                    if pending.is_empty() {
                        return Err(err);
                    }
                    let list = pending.join(", ");
                    return Err(err.context(format!(
                        "Stopped half way. These may have been sent and get checked before the next send: {list}"
                    )));
                }
            };
            auth_aborted = batch.auth_blocked;

            dispatch_total_ms = batch.dispatch_total_ms;
            settle_total_ms = batch.settle_ms;
            verify_total_ms = batch.verify_total_ms;

            let mut seen_spec_indices = std::collections::HashSet::with_capacity(specs.len());
            let mut batch_state_dirty = false;
            for item in batch.results {
                let Some(target) = due.get(item.idx) else {
                    return Err(anyhow!(
                        "Batch result returned out-of-bounds target index {}",
                        item.idx
                    ));
                };
                seen_spec_indices.insert(item.idx);
                let Some(msg) = messages.get(item.idx) else {
                    return Err(anyhow!(
                        "Batch result returned out-of-bounds message index {}",
                        item.idx
                    ));
                };
                match item.status.as_str() {
                    "ok" => {
                        sent_ok += 1;
                        if !ledger.is_unconfirmed(target) {
                            log.info(&format!(
                                "  [OK] Earlier message did arrive -> {}",
                                target.label
                            ));
                        } else if verbose {
                            log.info(&format!(
                                "  [OK] {} ({}) [dispatch={}ms, verify={}ms]",
                                target.label, item.header, item.dispatch_ms, item.verify_ms
                            ));
                        } else {
                            log.info(&format!("  [OK] Sent \"{msg}\" -> {}", target.label));
                        }
                        ledger.confirmed(target, msg, false)?;
                        batch_state_dirty = true;
                    }
                    "unconfirmed" => {
                        let err = unconfirmed_note(&item.error);
                        log.error(&format!("  [CHECK] {}: {err}", target.label));
                        failures.push((target.label.clone(), err));
                    }
                    "not_in_sidebar" => {
                        if target.user_id.is_some() {
                            fallback_indices.push((item.idx, msg.clone()));
                        } else {
                            let err = "Group conversation not found in inbox sidebar".to_string();
                            log.error(&format!("  [FAIL] {}: {err}", target.label));
                            failures.push((target.label.clone(), err));
                        }
                    }
                    "auth_required" => {
                        auth_aborted = true;
                        log.error(&format!("  [FAIL] {}: {}", target.label, item.error));
                        failures.push((target.label.clone(), item.error));
                    }
                    _ => {
                        ledger.not_sent(target, false)?;
                        batch_state_dirty = true;
                        let err = if item.error.is_empty() {
                            "Send failed".to_string()
                        } else {
                            item.error
                        };
                        log.error(&format!("  [FAIL] {}: {err}", target.label));
                        failures.push((target.label.clone(), err));
                    }
                }
            }
            if batch_state_dirty {
                ledger.flush()?;
            }

            for spec in &specs {
                if !seen_spec_indices.contains(&spec.idx) {
                    let target = &due[spec.idx];
                    let err = "Batch omitted result for target".to_string();
                    log.error(&format!("  [FAIL] {}: {err}", target.label));
                    failures.push((target.label.clone(), err));
                }
            }
        }

        // Account for any queued fallback targets if sidebar batch aborted on auth/CAPTCHA
        if auth_aborted {
            for (idx, _) in &fallback_indices {
                let target = &due[*idx];
                let err = "Skipped due to earlier auth/CAPTCHA abort".to_string();
                log.error(&format!("  [FAIL] {}: {err}", target.label));
                failures.push((target.label.clone(), err));
            }
        } else {
            for (pos, (idx, msg)) in fallback_indices.iter().enumerate() {
                let target = &due[*idx];
                match tiktok::send_dm_via_uid_fallback(
                    &mut browser,
                    target,
                    msg,
                    rechecks[*idx].as_ref(),
                    cfg.behavior.settle_ms,
                    cfg.behavior.verify_delivery,
                    cfg.behavior.max_retries,
                    verbose,
                    &mut |anchors| ledger.sending(target, msg, anchors),
                )
                .await
                {
                    Ok((d_out, Some(v_out))) if d_out.submitted && v_out.verified => {
                        sent_ok += 1;
                        if ledger.is_unconfirmed(target) {
                            log.info(&format!(
                                "  [OK] Sent \"{msg}\" -> {} (uid fallback)",
                                target.label
                            ));
                        } else {
                            log.info(&format!(
                                "  [OK] Earlier message did arrive -> {}",
                                target.label
                            ));
                        }
                        ledger.confirmed(target, msg, true)?;
                    }
                    Ok((d_out, v_opt)) => {
                        let unconfirmed =
                            d_out.submitted && v_opt.as_ref().is_some_and(|v| !v.rejected);
                        let mut err = v_opt
                            .and_then(|v| v.error)
                            .or(d_out.error)
                            .unwrap_or_else(|| "Fallback send failed".into());
                        if unconfirmed {
                            err = unconfirmed_note(&err);
                            log.error(&format!("  [CHECK] {}: {err}", target.label));
                        } else {
                            ledger.not_sent(target, true)?;
                            log.error(&format!("  [FAIL] {}: {err}", target.label));
                        }
                        failures.push((target.label.clone(), err));
                        if d_out.auth_required {
                            for (rem_idx, _) in &fallback_indices[pos + 1..] {
                                let rem = &due[*rem_idx];
                                let r_err = "Skipped due to earlier auth/CAPTCHA abort".to_string();
                                log.error(&format!("  [FAIL] {}: {r_err}", rem.label));
                                failures.push((rem.label.clone(), r_err));
                            }
                            break;
                        }
                    }
                    Err(err) => {
                        let mut msg_err = format!("{err:#}");
                        if ledger.is_unconfirmed(target) {
                            msg_err = unconfirmed_note(&msg_err);
                        }
                        log.error(&format!("  [FAIL] {}: {msg_err}", target.label));
                        failures.push((target.label.clone(), msg_err));
                    }
                }
            }
        }

        Ok(SessionOutcome {
            sent_ok,
            failures,
            inbox_ms,
            dispatch_ms: dispatch_total_ms,
            settle_ms: settle_total_ms,
            verify_ms: verify_total_ms,
        })
    }
    .await;

    let t_close = Instant::now();
    browser.close(false).await;
    let close_ms = t_close.elapsed().as_millis();

    let SessionOutcome {
        sent_ok,
        failures,
        inbox_ms,
        dispatch_ms,
        settle_ms,
        verify_ms,
    } = session_res?;
    let elapsed = t_total.elapsed().as_secs_f32();
    let mut summary = format!(
        "TikTokStreak ({run_date}): {sent_ok}/{} sent in {elapsed:.2}s",
        due.len()
    );
    if skipped > 0 {
        summary.push_str(&format!(", {skipped} skipped"));
    }
    if verbose {
        summary.push_str(&format!(
            "\nPhases: chrome={chrome_ms}ms, inbox={inbox_ms}ms, dispatch={dispatch_ms}ms, settle_wait={settle_ms}ms, verify={verify_ms}ms, close={close_ms}ms"
        ));
    }
    if !failures.is_empty() {
        let detail = failures
            .iter()
            .map(|(l, e)| format!("{l} ({e})"))
            .collect::<Vec<_>>()
            .join("; ");
        summary.push_str(&format!("\nFailed: {detail}"));
    }

    log.info(&format!("\n=== SUMMARY ===\n{summary}"));

    if !failures.is_empty() {
        send_webhook(cfg, &format!("⚠️ {summary}"), true, log).await;
        Ok(ExitCode::FAILURE)
    } else {
        if cfg.notifications.notify_on_success {
            send_webhook(cfg, &format!("🔥 {summary}"), false, log).await;
        }
        Ok(ExitCode::SUCCESS)
    }
}

fn pick_message(
    cfg: &Config,
    target: &Target,
    override_msg: Option<&str>,
    idx: usize,
    day_seed: usize,
) -> String {
    if let Some(m) = override_msg {
        return m.to_string();
    }
    if let Some(m) = target.message.as_deref().filter(|s| !s.is_empty()) {
        return m.to_string();
    }
    if cfg.randomize && !cfg.random_messages.is_empty() {
        return cfg.random_messages[(day_seed + idx) % cfg.random_messages.len()].clone();
    }
    cfg.message.clone()
}

fn truncate_chars(text: &str, max_chars: usize) -> String {
    let count = text.chars().count();
    if count <= max_chars {
        return text.to_string();
    }
    let keep = max_chars.saturating_sub(3);
    let mut out: String = text.chars().take(keep).collect();
    out.push_str("...");
    out
}

fn build_discord_payload(mention: &str, text: &str, is_failure: bool) -> serde_json::Value {
    let (allowed_users, allowed_roles) = if is_failure {
        parse_discord_allowed_mentions(mention)
    } else {
        (Vec::new(), Vec::new())
    };
    let full = if is_failure && !mention.is_empty() {
        format!("{mention} {text}")
    } else {
        text.to_string()
    };
    json!({
        "content": truncate_chars(&full, DISCORD_MAX_CHARS),
        "allowed_mentions": {
            "parse": [],
            "users": allowed_users,
            "roles": allowed_roles
        }
    })
}

async fn send_webhook(cfg: &Config, text: &str, is_failure: bool, log: &mut Logger) {
    if is_failure && !cfg.notifications.notify_on_failure {
        return;
    }
    let url = cfg.notifications.webhook_url.trim();
    if url.is_empty() {
        return;
    }
    let Ok(client) = reqwest::Client::builder()
        .connect_timeout(Duration::from_secs(5))
        .timeout(Duration::from_secs(10))
        .redirect(reqwest::redirect::Policy::none())
        .build()
    else {
        return;
    };
    let res = if is_discord_webhook(url) {
        let payload = build_discord_payload(&cfg.notifications.mention, text, is_failure);
        client.post(url).json(&payload).send().await
    } else if is_slack_webhook(url) {
        let body = if is_failure && !cfg.notifications.mention.is_empty() {
            format!("{} {text}", cfg.notifications.mention)
        } else {
            text.to_string()
        };
        client.post(url).json(&json!({ "text": body })).send().await
    } else {
        client.post(url).body(text.to_string()).send().await
    };
    match res {
        Ok(resp) if !resp.status().is_success() => {
            log.error(&format!(
                "[webhook] Delivery failed with HTTP {}",
                resp.status()
            ));
        }
        Err(_) => {
            log.error("[webhook] Delivery failed (network error; URL redacted)");
        }
        Ok(_) => {}
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sample_targets() -> Vec<Target> {
        vec![
            Target {
                label: "Sunny_Eri (@sunny_eri06)".into(),
                user_id: Some("111".into()),
                conversation_id: Some("0:1:1:111".into()),
                is_group: false,
                enabled: true,
                message: Some("per-friend".into()),
                days: vec![],
                priority: 0,
            },
            Target {
                label: "P GROUP".into(),
                user_id: None,
                conversation_id: Some("222".into()),
                is_group: true,
                enabled: true,
                message: None,
                days: vec![],
                priority: 0,
            },
            Target {
                label: "Study GROUP".into(),
                user_id: None,
                conversation_id: Some("333".into()),
                is_group: true,
                enabled: true,
                message: None,
                days: vec![],
                priority: 0,
            },
            Target {
                label: "Duplicate".into(),
                user_id: Some("444".into()),
                conversation_id: None,
                is_group: false,
                enabled: true,
                message: None,
                days: vec![],
                priority: 0,
            },
            Target {
                label: "Duplicate".into(),
                user_id: Some("555".into()),
                conversation_id: None,
                is_group: false,
                enabled: true,
                message: None,
                days: vec![],
                priority: 0,
            },
        ]
    }

    #[test]
    fn match_rejects_empty_ambiguous_and_duplicate_exact_labels_unless_all() {
        let targets = sample_targets();
        assert!(select_matching_indices(&targets, "", false, true).is_err());
        assert!(select_matching_indices(&targets, "   ", false, true).is_err());
        assert!(select_matching_indices(&targets, "@", false, true).is_err());
        assert!(select_matching_indices(&targets, "GROUP", false, true).is_err());
        assert!(select_matching_indices(&targets, "Duplicate", false, true).is_err());
        let no_all_err = select_matching_indices(&targets, "GROUP", false, false)
            .unwrap_err()
            .to_string();
        assert!(!no_all_err.contains("--all"));
        assert_eq!(
            select_matching_indices(&targets, "Duplicate", true, true).unwrap(),
            vec![3, 4]
        );
        assert_eq!(
            select_matching_indices(&targets, "GROUP", true, true).unwrap(),
            vec![1, 2]
        );
        assert_eq!(
            select_matching_indices(&targets, "P GROUP", false, true).unwrap(),
            vec![1]
        );
        assert_eq!(
            select_matching_indices(&targets, "111", false, true).unwrap(),
            vec![0]
        );
    }

    #[test]
    fn parse_editor_command_supports_flags_and_quoted_paths() {
        let (p, a) = parse_editor_command("code --wait").unwrap();
        assert_eq!(p, "code");
        assert_eq!(a, vec!["--wait"]);

        let (p2, a2) =
            parse_editor_command(r#""C:\Program Files\VS Code\Code.exe" --wait --new-window"#)
                .unwrap();
        assert_eq!(p2, r"C:\Program Files\VS Code\Code.exe");
        assert_eq!(a2, vec!["--wait", "--new-window"]);

        assert!(parse_editor_command("").is_err());
        assert!(parse_editor_command("\"unclosed").is_err());
    }

    #[test]
    fn discord_payload_restricts_allowed_mentions_and_truncates_utf8_safely() {
        let long = "🔥".repeat(2500);
        let payload = build_discord_payload("<@12345> @everyone", &long, true);
        let content = payload["content"].as_str().unwrap();
        assert!(content.chars().count() <= DISCORD_MAX_CHARS);
        assert!(content.ends_with("..."));
        assert_eq!(payload["allowed_mentions"]["parse"], json!([]));
        assert_eq!(payload["allowed_mentions"]["users"], json!(["12345"]));

        let success_payload = build_discord_payload("<@12345>", "ok @everyone", false);
        assert_eq!(success_payload["allowed_mentions"]["users"], json!([]));
    }

    #[test]
    fn pick_message_respects_cli_then_target_then_random_then_global() {
        let targets = sample_targets();
        let mut cfg = Config::default();
        cfg.message = "🔥".into();
        cfg.randomize = true;
        cfg.random_messages = vec!["a".into(), "b".into(), "c".into()];
        assert_eq!(pick_message(&cfg, &targets[0], Some("cli"), 0, 10), "cli");
        assert_eq!(pick_message(&cfg, &targets[0], None, 0, 10), "per-friend");
        assert_eq!(pick_message(&cfg, &targets[1], None, 0, 0), "a");
        assert_eq!(pick_message(&cfg, &targets[1], None, 0, 1), "b");
        assert_eq!(pick_message(&cfg, &targets[1], None, 1, 1), "c");
    }

    #[test]
    fn computes_duration_until_next_local_schedule_time_and_handles_overshoot() {
        use chrono::{NaiveDate, TimeZone};
        let base_date = NaiveDate::from_ymd_opt(2026, 6, 15).unwrap();
        let morning = chrono::Local
            .from_local_datetime(&base_date.and_hms_opt(8, 0, 0).unwrap())
            .single()
            .unwrap();
        let target_same = next_run_datetime(morning, 9, 30);
        assert_eq!(
            remaining_until(morning, target_same).unwrap().as_secs(),
            90 * 60
        );

        let target_next = next_run_datetime(morning, 0, 0);
        assert_eq!(
            remaining_until(morning, target_next).unwrap().as_secs(),
            16 * 3600
        );

        // Exact boundary schedules for tomorrow (never 0s spin)
        let target_exact = next_run_datetime(morning, 8, 0);
        assert_eq!(
            remaining_until(morning, target_exact).unwrap().as_secs(),
            24 * 3600
        );

        // Timer jitter or suspend overshoot past target_dt immediately triggers (never rolls to tomorrow)
        let after_target = target_same + chrono::Duration::milliseconds(50);
        assert!(remaining_until(after_target, target_same).is_none());
    }

    #[test]
    fn logger_rotates_file_above_max_bytes() {
        let dir = std::env::temp_dir().join(format!("ts_log_rot_{}", std::process::id()));
        let _ = std::fs::create_dir_all(&dir);
        let log_path = dir.join("test.log");
        let prev_path = dir.join("test.log.prev");
        let _ = std::fs::remove_file(&log_path);
        let _ = std::fs::remove_file(&prev_path);

        let mut logger = Logger::new(Some(&log_path));
        let big = "x".repeat(600 * 1024);
        logger.info(&big);
        assert!(!prev_path.exists());
        // Next write detects size > MAX_LOG_BYTES and rotates into test.log.prev
        logger.info("after rotation");
        assert!(prev_path.exists());
        let new_contents = std::fs::read_to_string(&log_path).unwrap();
        assert!(new_contents.contains("after rotation"));
        drop(logger);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn ledger_records_sends_before_they_are_confirmed_and_forgets_failed_ones() {
        let dir = std::env::temp_dir().join(format!("ts_ledger_{}", std::process::id()));
        let _ = std::fs::create_dir_all(&dir);
        let path = dir.join("state.json");
        let targets = sample_targets();
        let (sent, rejected, pending) = (&targets[0], &targets[1], &targets[3]);
        let today = local_snapshot().date;

        let mut state = State::default();
        let mut ledger = SendLedger::new(&mut state, &path);
        for t in [sent, rejected, pending] {
            ledger
                .sending(t, "🔥", vec!["dom:7000000000000000001".into()])
                .unwrap();
        }
        // On disk before any result is known, so a crash right here can't cause a second message
        let on_disk = load_state(&path).unwrap();
        assert_eq!(on_disk.sent.len(), 3);
        assert!(on_disk.sent.values().all(|r| !r.confirmed));

        ledger.confirmed(sent, "🔥", true).unwrap();
        ledger.not_sent(rejected, true).unwrap();
        assert_eq!(ledger.unconfirmed(), ["Duplicate"]);
        assert!(ledger.is_unconfirmed(pending));
        // A different target sharing the same label is not reported as unconfirmed
        let mut same_label_other = pending.clone();
        same_label_other.conversation_id = Some("0:1:999:999".into());
        assert!(!ledger.is_unconfirmed(&same_label_other));

        let state = load_state(&path).unwrap();
        assert!(state.sent[&sent.state_key()].confirmed);
        assert!(!state.sent.contains_key(&rejected.state_key()));
        assert!(recheck_for(&state, sent, &today).is_none());
        let recheck = recheck_for(&state, pending, &today).unwrap();
        assert_eq!(recheck.anchors, ["dom:7000000000000000001"]);
        // Yesterday's leftovers don't matter any more
        assert!(recheck_for(&state, pending, "2000-01-01").is_none());

        // Replacing a disproven same-day unconfirmed record then failing must not resurrect it
        let mut state2 = state;
        let mut ledger2 = SendLedger::new(&mut state2, &path);
        ledger2.sending(pending, "🔥", vec![]).unwrap();
        ledger2.not_sent(pending, true).unwrap();
        assert!(!ledger2.state.sent.contains_key(&pending.state_key()));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn failed_resend_brings_back_the_earlier_record() {
        let dir = std::env::temp_dir().join(format!("ts_ledger_prev_{}", std::process::id()));
        let _ = std::fs::create_dir_all(&dir);
        let path = dir.join("state.json");
        let target = &sample_targets()[0];
        // A state.json written by an older version has no `confirmed` field and counts as confirmed
        let old = r#"{"sent":{"cid:0:1:1:111":{"label":"Sunny","date":"2026-01-01","time":"00:00:01","message":"hi"}}}"#;
        std::fs::write(&path, old).unwrap();
        let mut state = load_state(&path).unwrap();
        assert!(state.sent["cid:0:1:1:111"].confirmed);

        let mut ledger = SendLedger::new(&mut state, &path);
        ledger.sending(target, "🔥", vec![]).unwrap();
        ledger.sending(target, "🔥", vec![]).unwrap();
        ledger.not_sent(target, true).unwrap();
        assert_eq!(ledger.state.sent["cid:0:1:1:111"].date, "2026-01-01");

        // An unconfirmed `--force` resend leaves today's confirmed record alone; confirming updates it
        ledger.sending(target, "🔥", vec![]).unwrap();
        ledger.confirmed(target, "🔥", true).unwrap();
        ledger.sending(target, "again", vec![]).unwrap();
        assert!(ledger.is_unconfirmed(target));
        assert!(ledger.state.sent["cid:0:1:1:111"].confirmed);
        assert_eq!(ledger.state.sent["cid:0:1:1:111"].message, "🔥");
        ledger.confirmed(target, "again", true).unwrap();
        assert_eq!(ledger.state.sent["cid:0:1:1:111"].message, "again");

        // Failed save_state rolls back all in-memory ledger mutations (not clicked, not in state.sent)
        let other = &sample_targets()[1];
        let mut ledger = SendLedger::new(&mut state, Path::new("/no/such/dir/state.json"));
        assert!(ledger.sending(other, "🔥", vec![]).is_err());
        assert!(!ledger.is_unconfirmed(other));
        assert!(ledger.unconfirmed().is_empty());
        assert!(!ledger.state.sent.contains_key(&other.state_key()));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn cli_accepts_negative_priority_and_scheduled_runs() {
        let add = Cli::try_parse_from(["tiktok-streak", "add", "@friend", "--priority", "-1"]);
        assert!(matches!(
            add.unwrap().command,
            Commands::Add {
                priority: Some(-1),
                ..
            }
        ));
        let run = Cli::try_parse_from([
            "tiktok-streak",
            "--dir",
            "x",
            "run",
            "--retry",
            "--log-file",
            "l",
        ]);
        assert!(matches!(
            run.unwrap().command,
            Commands::Run { retry: true, .. }
        ));
        // `--retry` conflicts with interactive/manual override flags
        assert!(Cli::try_parse_from(["tiktok-streak", "run", "--retry", "--force"]).is_err());
        assert!(Cli::try_parse_from(["tiktok-streak", "run", "--retry", "--headed"]).is_err());
        assert!(Cli::try_parse_from(["tiktok-streak", "run", "--retry", "--only", "a"]).is_err());
        assert!(
            Cli::try_parse_from(["tiktok-streak", "run", "--retry", "--message", "hi"]).is_err()
        );
    }
}
