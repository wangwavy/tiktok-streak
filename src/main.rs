mod alerts;
mod cdp;
mod config;
mod config_cmd;
mod daemon;
#[cfg(target_os = "windows")]
mod job_object;
mod ledger;
mod lock;
mod log;
mod login;
mod run;
mod schedule;
mod signals;
mod sync;
mod tiktok;

use alerts::{Alert, Audience, alert_without_config, send_alert};
use anyhow::{Context, Result, anyhow};
use cdp::BrowserSession;
use clap::{Parser, Subcommand};
use config::{
    Target, find_exact, load_config, load_or_default_config, load_state, local_snapshot,
    parse_and_validate_days, resolve_base_dir, save_config, save_state, weekday_short,
};
use config_cmd::cmd_config;
use daemon::{cmd_daemon, run_with_retries};
use lock::{LockError, RunLock};
use log::Logger;
use login::{clear_profile, cmd_login, put_back_old_profile};
use run::{RunOptions, run_once};
use schedule::Installed;
use signals::ShutdownSignal;
use std::path::PathBuf;
use std::process::ExitCode;
use sync::{install_schedule, remove_renamed_task, sync_schedule_if_needed};

/// How long `login` waits for the user to sign in
pub const LOGIN_SECS: u64 = 300;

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
        #[arg(long, allow_hyphen_values = true)]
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
        #[arg(allow_hyphen_values = true)]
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
        /// Send to one target only: its label, @handle, user_id, or conversation_id
        #[arg(long)]
        only: Option<String>,
        /// Override the message text for this run
        #[arg(long, allow_hyphen_values = true)]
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
    Set {
        key: String,
        #[arg(allow_hyphen_values = true)]
        value: String,
    },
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
    Install {
        /// Take over a task with this name that belongs to another folder
        #[arg(long)]
        force: bool,
    },
    /// Show current OS scheduled task status
    Status,
    /// Remove the OS scheduled task
    Remove {
        /// Remove the task even if it belongs to another folder
        #[arg(long)]
        force: bool,
    },
}

#[tokio::main(flavor = "current_thread")]
async fn main() -> ExitCode {
    let cli = Cli::parse();
    // `run`, `daemon` and `login` handle signals themselves. The others could leave their browser
    // running, and that would keep `.profile` busy when the next scheduled run starts.
    let opens_browser = matches!(
        cli.command,
        Commands::Status | Commands::List | Commands::Add { .. } | Commands::Resolve { .. }
    );
    let result = if opens_browser {
        let mut shutdown = ShutdownSignal::new();
        tokio::select! {
            res = real_main(cli) => res,
            _ = shutdown.wait() => Err(anyhow!("Interrupted")),
        }
    } else {
        real_main(cli).await
    };
    match result {
        Ok(code) => code,
        Err(err) => {
            eprintln!("Error: {err:#}");
            ExitCode::FAILURE
        }
    }
}

async fn real_main(cli: Cli) -> Result<ExitCode> {
    let base_dir = resolve_base_dir(cli.dir.as_deref())?;
    let config_path = base_dir.join("config.toml");
    let state_path = base_dir.join("state.json");
    let profile_dir = base_dir.join(".profile");

    match cli.command {
        Commands::Logout => {
            let _lock = RunLock::acquire_anyhow(&base_dir)?;
            clear_profile(&profile_dir)?;
            // What a `relogin` that was killed leaves behind
            for old in [".profile.old", ".profile.tmp.old"] {
                let old = base_dir.join(old);
                if old.exists() {
                    clear_profile(&old)?;
                }
            }
            Ok(ExitCode::SUCCESS)
        }

        Commands::Relogin => {
            let _lock = RunLock::acquire_anyhow(&base_dir)?;
            put_back_old_profile(&profile_dir)?;
            // The old sign-in stays until there is a new one
            let old = base_dir.join(".profile.old");
            if profile_dir.exists() {
                std::fs::rename(&profile_dir, &old)
                    .with_context(|| format!("Failed to set {} aside", profile_dir.display()))?;
            }
            let result = cmd_login(&base_dir, &config_path, &state_path, &profile_dir).await;
            if !old.exists() {
                return result;
            }
            put_back_old_profile(&profile_dir)?;
            println!("Your earlier sign-in was put back.");
            result
        }

        Commands::Login => {
            let _lock = RunLock::acquire_anyhow(&base_dir)?;
            // Left by a `relogin` that was killed, it would replace the sign-in made now
            put_back_old_profile(&profile_dir)?;
            cmd_login(&base_dir, &config_path, &state_path, &profile_dir).await
        }

        Commands::Config { action } => {
            cmd_config(action, &base_dir, &config_path, &state_path).await
        }

        Commands::Status => {
            let _lock = RunLock::acquire_anyhow(&base_dir)?;
            let cfg = load_config(&config_path)?;
            let mut state = load_state(&state_path)?;
            state.follow_changed_keys(&cfg.targets);
            let snap = local_snapshot();
            put_back_old_profile(&profile_dir)?;

            let mut browser = BrowserSession::launch(
                &profile_dir,
                true,
                cfg.behavior.browser_path.as_deref(),
                false,
            )
            .await?;
            let session = browser.has_tiktok_session().await;
            browser.close(false).await;

            let installed = schedule::installed_task(&cfg.schedule.task_name, &base_dir);

            println!(
                "Session  : {}",
                match session {
                    Ok(true) => "OK (sessionid present)".to_string(),
                    Ok(false) => "MISSING — run `tiktok-streak login`".to_string(),
                    Err(err) => format!("unknown, the browser did not answer: {err:#}"),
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
                match installed {
                    Ok(Installed::Ours) => "installed".to_string(),
                    Ok(Installed::Nothing) => "not installed".to_string(),
                    Ok(Installed::OtherFolder(folder)) =>
                        format!("not installed, the name is taken by {}", folder.display()),
                    Err(err) => format!("unknown: {err:#}"),
                }
            );
            println!("Today    : {} ({})", snap.date, weekday_short(snap.weekday));
            println!("Targets  : {} configured", cfg.targets.len());

            for t in &cfg.targets {
                let key = t.state_key();
                let last = state.sent.get(&key);
                let status = if !t.enabled {
                    "disabled"
                } else if !t.is_scheduled_for_weekday(snap.weekday) {
                    "off-day"
                } else {
                    match last.filter(|r| r.is_for(&snap.date)) {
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
            put_back_old_profile(&profile_dir)?;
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
            for r in &rows {
                let kind = if r.is_group { "group" } else { "dm   " };
                let configured = cfg.targets.iter().any(|t| {
                    match (t.conversation_id.as_deref(), t.user_id.as_deref()) {
                        (Some(cid), _) if !cid.is_empty() => cid == r.cid,
                        (_, Some(uid)) if !r.is_group => {
                            let times =
                                |cid: &str| cid.split(':').skip(2).filter(|p| *p == uid).count();
                            let in_dms = rows
                                .iter()
                                .filter(|o| !o.is_group && times(&o.cid) > 0)
                                .count();
                            let wanted = if in_dms > 1 { 2 } else { 1 };
                            times(&r.cid) >= wanted
                        }
                        _ => false,
                    }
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
            put_back_old_profile(&profile_dir)?;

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
                    let chosen = tiktok::find_group(&rows, &target)?;
                    Ok(Target {
                        label: cleaned_label.clone().unwrap_or_else(|| chosen.nick.clone()),
                        user_id: None,
                        conversation_id: Some(chosen.cid.clone()),
                        handle: None,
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

                    let rows = tiktok::list_inbox_conversations(&mut browser)
                        .await
                        .unwrap_or_default();
                    let me = tiktok::get_logged_in_handle(&mut browser).await;
                    let is_me = me.ok().flatten().map(|me| me.eq_ignore_ascii_case(&handle));
                    let cid = tiktok::find_dm(&rows, &uid, is_me)?;

                    let mut target = Target {
                        label: cleaned_label
                            .clone()
                            .unwrap_or_else(|| format!("{nick} (@{handle})")),
                        user_id: Some(uid),
                        conversation_id: cid,
                        handle: None,
                        is_group: false,
                        enabled: true,
                        message: cleaned_message.clone(),
                        days: days_vec.clone(),
                        priority: priority.unwrap_or(0),
                    };
                    target.set_handle(&handle);
                    Ok(target)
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
                if let Some(handle) = new_target.handle() {
                    existing.set_handle(handle);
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
                let existing_id = existing.id().map(str::to_string);
                let new_handle = existing.handle().map(|h| h.to_lowercase());

                // Save config first; only migrate state.json after config persisted cleanly.
                save_config(&config_path, &cfg)?;
                let mut state_dirty = false;
                if old_key != new_key
                    && let Some(rec) = state.sent.remove(&old_key)
                {
                    state.sent.insert(new_key, rec);
                    state_dirty = true;
                }
                if let Some(id) = existing_id
                    && let Some(old_cached) = state.handles.get(&id)
                    && new_handle.as_deref() != Some(old_cached.as_str())
                {
                    state.handles.remove(&id);
                    state_dirty = true;
                }
                if state_dirty {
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
            if cfg.schedule.enabled && state.schedule_signature.is_none() {
                println!(
                    "The daily run is not scheduled yet. `tiktok-streak run` sends today's messages and schedules it."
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
            put_back_old_profile(&profile_dir)?;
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
            let installed = || schedule::installed_task(&cfg.schedule.task_name, &base_dir);
            match action {
                ScheduleAction::Install { force } => {
                    if config::is_missing(&config_path)? {
                        return Err(anyhow!(
                            "There is no config.toml in {}. Add a friend first with `tiktok-streak add @handle`.",
                            base_dir.display()
                        ));
                    }
                    if !cfg.schedule.enabled {
                        return Err(anyhow!(
                            "`schedule.enabled` is false in config.toml. Run `tiktok-streak config set schedule.enabled true` first."
                        ));
                    }
                    if !force && let Installed::OtherFolder(folder) = installed()? {
                        return Err(anyhow!(
                            "{} Or pass `--force` to take it over.",
                            schedule::other_folder_note(&cfg.schedule.task_name, &folder)
                        ));
                    }
                    install_schedule(&cfg, &mut state, &state_path, &base_dir, &exe)?;
                    println!(
                        "Scheduled task '{}' installed on {} (daily at {}, first-boot catch-up={} after {}s).",
                        cfg.schedule.task_name,
                        schedule::platform_scheduler_name(),
                        cfg.schedule.time,
                        cfg.schedule.run_on_boot,
                        cfg.schedule.boot_delay_secs
                    );
                    if cfg.targets.is_empty() {
                        println!(
                            "There is nobody to message yet. Add a friend with `tiktok-streak add @handle`."
                        );
                    }
                }
                ScheduleAction::Status => match schedule::query_task_summary(&cfg.schedule)? {
                    Some(summary) => println!("{summary}"),
                    None => println!(
                        "Scheduled task '{}' is not installed. Run `tiktok-streak schedule install`.",
                        cfg.schedule.task_name
                    ),
                },
                ScheduleAction::Remove { force } => {
                    if !force && let Installed::OtherFolder(folder) = installed()? {
                        return Err(anyhow!(
                            "The scheduled task '{}' belongs to {}. Pass `--force` to remove it anyway.",
                            cfg.schedule.task_name,
                            folder.display()
                        ));
                    }
                    let mut removed_any = schedule::remove_task_by_name(&cfg.schedule.task_name)?;
                    removed_any |= remove_renamed_task(&cfg, &state, &base_dir)?;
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
            let trimmed_message = message.as_deref().map(str::trim);
            if let Some(msg) = trimmed_message
                && msg.is_empty()
            {
                return Err(anyhow!("`--message` cannot be empty"));
            }

            let mut log = Logger::new(log_file.as_deref());
            let to = if retry {
                Audience::away(&base_dir)
            } else {
                Audience::AtTheKeyboard
            };
            let lock = match RunLock::acquire(&base_dir) {
                Ok(l) => Some(l),
                Err(LockError::AlreadyHeld) if retry => None,
                Err(LockError::AlreadyHeld) => {
                    println!("[SKIP] Another tiktok-streak process is already running.");
                    return Ok(ExitCode::SUCCESS);
                }
                Err(LockError::Io(err)) => {
                    let msg = format!("Could not run today's sends: {err:#}");
                    alert_without_config(&config_path, &msg, to, &mut log).await;
                    return Ok(ExitCode::FAILURE);
                }
            };

            if retry {
                let mut shutdown = ShutdownSignal::new();
                let outcome = run_with_retries(
                    &base_dir,
                    &config_path,
                    &state_path,
                    &profile_dir,
                    lock,
                    !no_schedule_sync,
                    verbose,
                    "RUN",
                    &mut log,
                    &mut shutdown,
                )
                .await;
                return Ok(outcome.exit_code());
            }

            let cfg = match load_config(&config_path) {
                Ok(c) => c,
                Err(err) => {
                    alert_without_config(&config_path, &format!("{err:#}"), to, &mut log).await;
                    return Ok(ExitCode::FAILURE);
                }
            };
            let mut state = match load_state(&state_path) {
                Ok(s) => s,
                Err(err) => {
                    let msg = format!("{err:#}");
                    log.error(&msg);
                    send_alert(&cfg, &Alert::failure(&msg), to, &mut log).await;
                    return Ok(ExitCode::FAILURE);
                }
            };

            // Scheduling can start a run for everybody right away, which a run for one friend or
            // with another text doesn't ask for
            let is_daily_run = !force && only.is_none() && trimmed_message.is_none();
            if is_daily_run && !no_schedule_sync {
                sync_schedule_if_needed(&cfg, &mut state, &state_path, &base_dir, &mut log, true);
            }

            let only = match only {
                Some(query) => Some(select_matching_indices(&cfg.targets, &query, false, false)?),
                None => None,
            };
            let opts = RunOptions {
                headed,
                force,
                only: only.as_deref(),
                message: trimmed_message,
                verbose,
            };
            let (outcome, alert) = run_once(
                &cfg,
                &mut state,
                &state_path,
                &profile_dir,
                opts,
                &mut log,
                &mut ShutdownSignal::new(),
            )
            .await;
            if let Some(alert) = alert {
                send_alert(&cfg, &alert, to, &mut log).await;
            }
            Ok(outcome.exit_code())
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

/// Targets for a filter: a `@handle` is that one friend, anything else also matches a part of a label.
fn filter_targets(targets: &[Target], filter: &str) -> Vec<usize> {
    if filter.trim().starts_with('@') {
        return find_exact(targets, filter);
    }
    (0..targets.len())
        .filter(|&i| targets[i].matches_filter(filter))
        .collect()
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

    let exact = find_exact(targets, query);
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

    let partial = filter_targets(targets, query);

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

#[cfg(test)]
mod tests {
    use super::*;

    pub fn sample_targets() -> Vec<Target> {
        vec![
            Target {
                label: "Sunny (@sunny_06)".into(),
                user_id: Some("111".into()),
                conversation_id: Some("0:1:1:111".into()),
                handle: None,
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
                handle: None,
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
                handle: None,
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
                handle: None,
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
                handle: None,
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
