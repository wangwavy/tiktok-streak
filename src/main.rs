mod cdp;
mod config;
mod lock;
mod schedule;
mod tiktok;

use anyhow::{Context, Result, anyhow};
use cdp::BrowserSession;
use chrono::{Datelike, Local};
use clap::{Parser, Subcommand};
use config::{
    Config, SentRecord, State, Target, is_discord_webhook, load_config, load_or_default_config,
    load_state, local_now_parts, local_time_now, local_today, resolve_base_dir, save_config,
    save_state,
};
use lock::{LockError, RunLock};
use serde_json::json;
use std::fs::OpenOptions;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::process::ExitCode;
use std::time::{Duration, Instant};
use tokio::time::{sleep, timeout};

const GLOBAL_RUN_TIMEOUT: Duration = Duration::from_secs(300);
const MAX_LOG_BYTES: u64 = 512 * 1024;

#[derive(Parser)]
#[command(
    name = "tiktok-streak",
    version,
    about = "Fast, headless Rust TikTok streak saver with immutable IDs and auto-scheduling"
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
    /// Add a friend (@handle) or group (--group "Name") to config.toml automatically using immutable IDs
    Add {
        /// Friend @handle (or group name when --group is passed)
        target: String,
        /// Treat target as a group chat name in your inbox
        #[arg(long)]
        group: bool,
        /// Optional friendly display label override
        #[arg(long)]
        label: Option<String>,
    },
    /// Remove a friend or group from config.toml by exact label/ID or unique substring
    Remove {
        /// Label, @handle, user_id, or conversation_id
        query: String,
        /// Allow removing multiple matching targets at once
        #[arg(long)]
        all: bool,
    },
    /// Resolve a @handle to its immutable numeric user_id
    Resolve {
        /// TikTok handle (with or without @)
        handle: String,
    },
    /// Manage the automatic Windows Scheduled Task (defaults to 00:00 + first-boot catch-up)
    Schedule {
        #[command(subcommand)]
        action: ScheduleAction,
    },
    /// Send streak messages to all due targets (headless by default)
    Run {
        /// Show the browser window while running
        #[arg(long)]
        headed: bool,
        /// Ignore today's already-sent state and resend
        #[arg(long)]
        force: bool,
        /// Filter to targets matching label, user_id, or conversation_id
        #[arg(long)]
        only: Option<String>,
        /// Override the message text for this run
        #[arg(long)]
        message: Option<String>,
        /// Print extra diagnostic details
        #[arg(short, long)]
        verbose: bool,
        /// Skip automatic scheduled task sync on this run
        #[arg(long)]
        no_schedule_sync: bool,
        /// Append run output into a log file (rotates automatically above 512 KiB)
        #[arg(long)]
        log_file: Option<PathBuf>,
    },
}

#[derive(Subcommand)]
enum ScheduleAction {
    /// Install or update the Windows Scheduled Task from config.toml [schedule]
    Install,
    /// Show current Windows Scheduled Task status
    Status,
    /// Remove the Windows Scheduled Task
    Remove,
}

struct Logger {
    file: Option<std::fs::File>,
}

impl Logger {
    fn new(path: Option<&Path>) -> Self {
        let file = path.and_then(|p| {
            // Rotate oversized log instead of truncating recent runs on every invocation
            if let Ok(meta) = std::fs::metadata(p)
                && meta.len() > MAX_LOG_BYTES
            {
                let backup = p.with_extension("log.prev");
                let _ = std::fs::rename(p, backup);
            }
            let mut f = OpenOptions::new().create(true).append(true).open(p).ok()?;
            let (date, time) = local_now_parts();
            let _ = writeln!(f, "\n--- run {date} {time} ---");
            Some(f)
        });
        Self { file }
    }

    fn info(&mut self, msg: &str) {
        println!("{msg}");
        if let Some(f) = &mut self.file {
            let _ = writeln!(f, "[{}] {msg}", local_time_now());
        }
    }

    fn error(&mut self, msg: &str) {
        eprintln!("{msg}");
        if let Some(f) = &mut self.file {
            let _ = writeln!(f, "[{}] ERROR: {msg}", local_time_now());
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

        Commands::Status => {
            let _lock = RunLock::acquire_anyhow(&base_dir)?;
            let cfg = load_config(&config_path)?;
            let state = load_state(&state_path)?;
            let today = local_today();

            let mut browser =
                BrowserSession::launch(&profile_dir, true, cfg.browser_path.as_deref(), false)
                    .await?;
            let has_cookie = browser.has_tiktok_session().await.unwrap_or(false);
            browser.close().await;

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
                "Schedule : {} (time={}, boot_catchup={}, task={})",
                if cfg.schedule.enabled {
                    "enabled"
                } else {
                    "disabled"
                },
                cfg.schedule.time,
                cfg.schedule.run_on_boot,
                if task_installed {
                    "installed"
                } else {
                    "not installed"
                }
            );
            println!("Today    : {today}");
            println!("Targets  : {} configured", cfg.targets.len());

            for t in &cfg.targets {
                let key = t.state_key();
                let last = state.sent.get(&key);
                let status = if !t.enabled {
                    "disabled"
                } else if last.map(|r| r.date.as_str()) == Some(today.as_str()) {
                    "sent today"
                } else {
                    "due"
                };
                let kind = if t.is_group { "group" } else { "dm" };
                let last_str = last
                    .map(|r| format!("{} {}", r.date, r.time))
                    .unwrap_or_else(|| "never".to_string());
                println!("  - [{kind}] {}: {status} (last: {last_str})", t.label);
            }
            Ok(ExitCode::SUCCESS)
        }

        Commands::List => {
            let _lock = RunLock::acquire_anyhow(&base_dir)?;
            let cfg = load_or_default_config(&config_path)?;
            let mut browser =
                BrowserSession::launch(&profile_dir, true, cfg.browser_path.as_deref(), true)
                    .await?;
            let rows = tiktok::list_inbox_conversations(&mut browser).await;
            browser.close().await;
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
        } => {
            if target.trim().is_empty() {
                return Err(anyhow!("Target cannot be empty"));
            }
            let _lock = RunLock::acquire_anyhow(&base_dir)?;
            let mut cfg = load_or_default_config(&config_path)?;
            let mut state = load_state(&state_path)?;

            let mut browser =
                BrowserSession::launch(&profile_dir, true, cfg.browser_path.as_deref(), true)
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
                        label: label.unwrap_or_else(|| chosen.nick.clone()),
                        user_id: None,
                        conversation_id: Some(chosen.cid.clone()),
                        is_group: true,
                        enabled: true,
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
                        label: label.unwrap_or_else(|| format!("{nick} (@{handle})")),
                        user_id: Some(uid),
                        conversation_id: cid,
                        is_group: false,
                        enabled: true,
                    })
                }
            }
            .await;

            browser.close().await;
            let new_target = resolve_result?;

            if let Some(existing) = cfg
                .targets
                .iter_mut()
                .find(|t| t.same_identity(&new_target))
            {
                let old_key = existing.state_key();
                existing.label = new_target.label.clone();
                if new_target.conversation_id.is_some() {
                    existing.conversation_id = new_target.conversation_id.clone();
                }
                existing.enabled = true;
                let new_key = existing.state_key();
                let updated_label = existing.label.clone();

                // Migrate state_key if a uid-only target gained its conversation_id
                if old_key != new_key
                    && let Some(rec) = state.sent.remove(&old_key)
                {
                    state.sent.insert(new_key, rec);
                    let _ = save_state(&state_path, &state);
                }

                save_config(&config_path, &cfg)?;
                println!("Updated existing target in config.toml: {updated_label}");
            } else {
                println!(
                    "Added {} (user_id={:?}, conversation_id={:?}) to {}",
                    new_target.label,
                    new_target.user_id,
                    new_target.conversation_id,
                    config_path.display()
                );
                cfg.targets.push(new_target);
                save_config(&config_path, &cfg)?;
            }
            Ok(ExitCode::SUCCESS)
        }

        Commands::Remove { query, all } => {
            let mut cfg = load_config(&config_path)?;
            let indices = select_remove_indices(&cfg.targets, &query, all)?;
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

        Commands::Resolve { handle } => {
            let clean = tiktok::validate_tiktok_handle(&handle)?;
            let _lock = RunLock::acquire_anyhow(&base_dir)?;
            let cfg = load_or_default_config(&config_path)?;
            let mut browser =
                BrowserSession::launch(&profile_dir, true, cfg.browser_path.as_deref(), true)
                    .await?;
            let res = tiktok::resolve_handle(&mut browser, &clean).await;
            browser.close().await;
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
            let cfg = load_or_default_config(&config_path)?;
            let mut state = load_state(&state_path)?;
            let exe = std::env::current_exe().context("Failed to locate current executable")?;
            match action {
                ScheduleAction::Install => {
                    if !cfg.schedule.enabled {
                        return Err(anyhow!(
                            "`schedule.enabled` is false in config.toml. Set `enabled = true` to install."
                        ));
                    }
                    if let Some(prev) = state.installed_task_name.as_deref()
                        && prev != cfg.schedule.task_name
                    {
                        let _ = schedule::remove_task_by_name(prev);
                    }
                    schedule::install_task(&cfg.schedule, &exe, &base_dir)?;
                    state.schedule_signature = Some(cfg.schedule.signature(&exe, &base_dir));
                    state.installed_task_name = Some(cfg.schedule.task_name.clone());
                    save_state(&state_path, &state)?;
                    println!(
                        "Scheduled task '{}' installed (daily at {}, first-boot catch-up={}).",
                        cfg.schedule.task_name, cfg.schedule.time, cfg.schedule.run_on_boot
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
                    let removed = schedule::remove_task(&cfg.schedule)?;
                    state.schedule_signature = None;
                    state.installed_task_name = None;
                    let _ = save_state(&state_path, &state);
                    if removed {
                        println!("Removed scheduled task '{}'.", cfg.schedule.task_name);
                    } else {
                        println!(
                            "Scheduled task '{}' was not installed.",
                            cfg.schedule.task_name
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

            // Acquire exclusive OS lock BEFORE opening log file so concurrent runs never clobber logs.
            let _lock = match RunLock::acquire(&base_dir) {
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
                    send_webhook(&cfg, &format!("⚠️ Streak Saver: {msg}"), &mut log).await;
                    return Ok(ExitCode::FAILURE);
                }
            };

            if !no_schedule_sync {
                sync_schedule_if_needed(&cfg, &mut state, &state_path, &base_dir, &mut log);
            }

            let run_future = execute_run(
                &cfg,
                &mut state,
                &state_path,
                &profile_dir,
                headed,
                force,
                only.as_deref(),
                message.as_deref(),
                verbose,
                &mut log,
            );

            tokio::select! {
                res = timeout(GLOBAL_RUN_TIMEOUT, run_future) => {
                    match res {
                        Ok(Ok(code)) => Ok(code),
                        Ok(Err(err)) => {
                            let msg = format!("Run failed: {err:#}");
                            log.error(&msg);
                            send_webhook(&cfg, &format!("⚠️ Streak Saver: {msg}"), &mut log).await;
                            Ok(ExitCode::FAILURE)
                        }
                        Err(_) => {
                            let msg = format!("Run aborted after global timeout ({}s)", GLOBAL_RUN_TIMEOUT.as_secs());
                            log.error(&msg);
                            send_webhook(&cfg, &format!("⚠️ Streak Saver: {msg}"), &mut log).await;
                            Ok(ExitCode::FAILURE)
                        }
                    }
                }
                _ = tokio::signal::ctrl_c() => {
                    log.error("Interrupted by Ctrl+C — shutting down cleanly.");
                    Ok(ExitCode::FAILURE)
                }
            }
        }
    }
}

fn select_remove_indices(
    targets: &[Target],
    query: &str,
    allow_multiple: bool,
) -> Result<Vec<usize>> {
    let cleaned = query.trim().trim_start_matches('@');
    if cleaned.is_empty() {
        return Err(anyhow!(
            "Refusing to remove with an empty query. Specify a friend/group label or ID."
        ));
    }

    let exact: Vec<usize> = targets
        .iter()
        .enumerate()
        .filter(|(_, t)| t.matches_exact(query))
        .map(|(i, _)| i)
        .collect();
    if !exact.is_empty() {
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
        return Err(anyhow!(
            "Query {query:?} matched {} targets ({names}). Pass a more specific name/ID or `--all`.",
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
    println!("Opening browser at https://www.tiktok.com/login ...");
    println!(
        "Sign in manually (complete any 2FA / verification). Window closes automatically once logged in."
    );

    let mut browser =
        BrowserSession::launch(profile_dir, false, cfg.browser_path.as_deref(), false).await?;

    let login_res: Result<(bool, Option<String>)> = async {
        browser.navigate("https://www.tiktok.com/login").await?;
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
                    if browser.has_tiktok_session().await.unwrap_or(false) {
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

    browser.close().await;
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
        let mut state = load_state(state_path).unwrap_or_default();
        let mut log = Logger::new(None);
        sync_schedule_if_needed(&cfg, &mut state, state_path, base_dir, &mut log);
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
) {
    // If scheduling was disabled in config.toml, clean up any previously auto-installed task.
    if !cfg.schedule.enabled {
        if let Some(prev_name) = state.installed_task_name.clone() {
            match schedule::remove_task_by_name(&prev_name) {
                Ok(true) => log.info(&format!(
                    "[SCHEDULE] Removed disabled Windows task '{prev_name}'."
                )),
                Ok(false) => {}
                Err(err) => log.error(&format!(
                    "[SCHEDULE] Failed removing disabled task '{prev_name}': {err:#}"
                )),
            }
            state.schedule_signature = None;
            state.installed_task_name = None;
            let _ = save_state(state_path, state);
        }
        return;
    }

    let Ok(exe) = std::env::current_exe() else {
        return;
    };
    let expected_sig = cfg.schedule.signature(&exe, base_dir);

    // Fast path: if signature already matches state.json, skip spawning schtasks.exe completely!
    if state.schedule_signature.as_deref() == Some(expected_sig.as_str()) {
        return;
    }

    // Remove renamed previous task if task_name changed
    if let Some(prev_name) = state.installed_task_name.as_deref()
        && prev_name != cfg.schedule.task_name
    {
        let _ = schedule::remove_task_by_name(prev_name);
    }

    match schedule::install_task(&cfg.schedule, &exe, base_dir) {
        Ok(()) => {
            state.schedule_signature = Some(expected_sig);
            state.installed_task_name = Some(cfg.schedule.task_name.clone());
            let _ = save_state(state_path, state);
            log.info(&format!(
                "[SCHEDULE] Auto-configured Windows task '{}' (daily {}, boot_catchup={}).",
                cfg.schedule.task_name, cfg.schedule.time, cfg.schedule.run_on_boot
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
    let started = Instant::now();
    let run_date = local_today();
    let day_seed = Local::now().ordinal() as usize;

    let mut due = Vec::new();
    let mut skipped = 0usize;

    for t in &cfg.targets {
        if !t.enabled {
            continue;
        }
        if let Some(flt) = only
            && !t.matches_filter(flt)
        {
            continue;
        }
        let key = t.state_key();
        if !force && state.sent.get(&key).map(|r| r.date.as_str()) == Some(run_date.as_str()) {
            skipped += 1;
            log.info(&format!(
                "[SKIP] {} (already sent today at {})",
                t.label, state.sent[&key].time
            ));
        } else {
            due.push(t.clone());
        }
    }

    if due.is_empty() {
        if skipped > 0 {
            log.info(&format!(
                "All {skipped} target(s) already messaged today ({run_date}). Use --force to resend."
            ));
            return Ok(ExitCode::SUCCESS);
        }
        log.error("No matching enabled targets in config.toml");
        return Ok(ExitCode::FAILURE);
    }

    let mut browser =
        BrowserSession::launch(profile_dir, !headed, cfg.browser_path.as_deref(), !headed).await?;

    let session_res: Result<(usize, Vec<(String, String)>)> = async {
        if !browser.has_tiktok_session().await.unwrap_or(false) {
            return Err(anyhow!(
                "No TikTok session cookie found. Run `tiktok-streak login` first."
            ));
        }

        tiktok::open_messages_inbox(&mut browser, verbose).await?;

        // ── Phase 1: Pipelined dispatch across all due targets ──────────────────
        struct Dispatched {
            target: Target,
            message: String,
            baseline: tiktok::ChatBaseline,
        }
        let mut dispatched: Vec<Dispatched> = Vec::with_capacity(due.len());
        let mut failures: Vec<(String, String)> = Vec::new();
        let mut auth_aborted = false;

        for (idx, target) in due.iter().enumerate() {
            let msg_text = pick_message(cfg, message_override, idx, day_seed);
            log.info(&format!(
                "[{}/{}] Dispatching \"{msg_text}\" -> {} ...",
                idx + 1,
                due.len(),
                target.label
            ));

            let mut outcome: Option<tiktok::DispatchOutcome> = None;
            let mut prior_baseline: Option<tiktok::ChatBaseline> = None;
            for attempt in 1..=2 {
                if attempt > 1 {
                    log.info("  -> Retrying dispatch (attempt 2/2)...");
                    sleep(Duration::from_millis(700)).await;
                }
                match tiktok::dispatch_message(
                    &mut browser,
                    target,
                    &msg_text,
                    prior_baseline.as_ref(),
                    verbose,
                )
                .await
                {
                    Ok(out) => {
                        if let Some(ref b) = out.baseline {
                            prior_baseline = Some(b.clone());
                        }
                        let stop = out.submitted || out.auth_required || out.terminal;
                        outcome = Some(out);
                        if stop {
                            break;
                        }
                    }
                    Err(err) => {
                        outcome = Some(tiktok::DispatchOutcome {
                            submitted: false,
                            baseline: prior_baseline.clone(),
                            error: Some(format!("{err:#}")),
                            auth_required: false,
                            terminal: false,
                        });
                    }
                }
            }

            let out = outcome.unwrap();
            if out.submitted {
                let baseline = out.baseline.unwrap_or(tiktok::ChatBaseline {
                    item_count: 0,
                    last_item_sig: String::new(),
                });
                dispatched.push(Dispatched {
                    target: target.clone(),
                    message: msg_text,
                    baseline,
                });
                if idx + 1 < due.len() {
                    sleep(Duration::from_millis(250)).await;
                }
            } else {
                let err_msg = out.error.unwrap_or_else(|| "Dispatch failed".to_string());
                log.error(&format!("  [FAIL] {}: {err_msg}", target.label));
                failures.push((target.label.clone(), err_msg));
                if out.auth_required {
                    auth_aborted = true;
                    // Account for every unverified dispatched target and every remaining skipped target.
                    for d in &dispatched {
                        failures.push((
                            d.target.label.clone(),
                            "Dispatched before auth/CAPTCHA abort (unverified)".into(),
                        ));
                    }
                    for remaining in &due[idx + 1..] {
                        failures.push((
                            remaining.label.clone(),
                            "Skipped due to earlier auth/CAPTCHA abort".into(),
                        ));
                    }
                    break;
                }
            }
        }

        // ── Phase 2: Single shared settle + full baseline-verified delivery sweep ──
        let mut sent_ok = 0usize;
        if !dispatched.is_empty() && !auth_aborted {
            sleep(Duration::from_millis(1800)).await;

            // Verify the last dispatched chat in-place first (0ms switch), then sweep 0..last.
            let last_idx = dispatched.len() - 1;
            let mut verify_order: Vec<usize> = Vec::with_capacity(dispatched.len());
            verify_order.push(last_idx);
            verify_order.extend(0..last_idx);

            for (step, &i) in verify_order.iter().enumerate() {
                let item = &dispatched[i];
                if step > 0
                    && let Err(err) =
                        tiktok::open_target_chat(&mut browser, &item.target, false).await
                {
                    let err_msg = format!("Verification could not reopen chat: {err:#}");
                    log.error(&format!("  [FAIL] {}: {err_msg}", item.target.label));
                    failures.push((item.target.label.clone(), err_msg));
                    continue;
                }

                match tiktok::verify_open_chat_delivery(&mut browser, &item.message, &item.baseline)
                    .await
                {
                    Ok(v) if v.verified => {
                        sent_ok += 1;
                        log.info(&format!(
                            "  [OK] Verified \"{}\": {}",
                            item.message, item.target.label
                        ));
                        let (verified_date, verified_time) = local_now_parts();
                        state.sent.insert(
                            item.target.state_key(),
                            SentRecord {
                                label: item.target.label.clone(),
                                date: verified_date,
                                time: verified_time,
                                message: item.message.clone(),
                            },
                        );
                        save_state(state_path, state)?;
                    }
                    Ok(v) => {
                        let err_msg = v
                            .error
                            .unwrap_or_else(|| "Delivery verification failed".to_string());
                        log.error(&format!("  [FAIL] {}: {err_msg}", item.target.label));
                        failures.push((item.target.label.clone(), err_msg));
                    }
                    Err(err) => {
                        let err_msg = format!("Verification error: {err:#}");
                        log.error(&format!("  [FAIL] {}: {err_msg}", item.target.label));
                        failures.push((item.target.label.clone(), err_msg));
                    }
                }
            }
        }

        Ok((sent_ok, failures))
    }
    .await;

    browser.close().await;

    let (sent_ok, failures) = session_res?;
    let elapsed = started.elapsed().as_secs_f32();
    let mut summary = format!(
        "tiktok-streak ({run_date}): {sent_ok}/{} sent in {elapsed:.1}s",
        due.len()
    );
    if skipped > 0 {
        summary.push_str(&format!(", {skipped} skipped"));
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
        send_webhook(cfg, &format!("⚠️ {summary}"), log).await;
        Ok(ExitCode::FAILURE)
    } else {
        if cfg.notify_on_success {
            send_webhook(cfg, &format!("🔥 {summary}"), log).await;
        }
        Ok(ExitCode::SUCCESS)
    }
}

fn pick_message(cfg: &Config, override_msg: Option<&str>, idx: usize, day_seed: usize) -> String {
    if let Some(m) = override_msg {
        return m.to_string();
    }
    if cfg.randomize && !cfg.random_messages.is_empty() {
        return cfg.random_messages[(day_seed + idx) % cfg.random_messages.len()].clone();
    }
    cfg.message.clone()
}

async fn send_webhook(cfg: &Config, text: &str, log: &mut Logger) {
    let url = cfg.webhook_url.trim();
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
        client
            .post(url)
            .json(&json!({ "content": text }))
            .send()
            .await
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
            },
            Target {
                label: "P GROUP".into(),
                user_id: None,
                conversation_id: Some("222".into()),
                is_group: true,
                enabled: true,
            },
            Target {
                label: "Study GROUP".into(),
                user_id: None,
                conversation_id: Some("333".into()),
                is_group: true,
                enabled: true,
            },
        ]
    }

    #[test]
    fn remove_rejects_empty_and_ambiguous_queries_unless_all() {
        let targets = sample_targets();
        assert!(select_remove_indices(&targets, "", false).is_err());
        assert!(select_remove_indices(&targets, "   ", false).is_err());
        assert!(select_remove_indices(&targets, "@", false).is_err());
        assert!(select_remove_indices(&targets, "GROUP", false).is_err());
        assert_eq!(
            select_remove_indices(&targets, "GROUP", true).unwrap(),
            vec![1, 2]
        );
        assert_eq!(
            select_remove_indices(&targets, "P GROUP", false).unwrap(),
            vec![1]
        );
        assert_eq!(
            select_remove_indices(&targets, "111", false).unwrap(),
            vec![0]
        );
    }

    #[test]
    fn pick_message_varies_across_days_and_honors_override() {
        let cfg = Config {
            message: "🔥".into(),
            randomize: true,
            random_messages: vec!["a".into(), "b".into(), "c".into()],
            ..Default::default()
        };
        assert_eq!(pick_message(&cfg, Some("custom"), 0, 10), "custom");
        assert_eq!(pick_message(&cfg, None, 0, 0), "a");
        assert_eq!(pick_message(&cfg, None, 0, 1), "b");
        assert_eq!(pick_message(&cfg, None, 1, 1), "c");
    }
}
