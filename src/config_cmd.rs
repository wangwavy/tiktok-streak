//! `tiktok-streak config`.

use crate::ConfigAction;
use crate::config::{
    Config, is_missing, load_config, load_or_default_config, load_state, redact_webhook_url,
    save_config, save_config_text, save_new_config,
};
use crate::lock::RunLock;
use crate::log::Logger;
use crate::signals::ShutdownSignal;
use crate::sync::sync_schedule_if_needed;
use anyhow::{Context, Result, anyhow};
use std::path::{Path, PathBuf};
use std::process::ExitCode;
use std::time::{Duration, Instant};

/// Splits an editor command string (e.g. `code --wait` or `"C:\Program Files\...\code.exe" --wait`)
/// into `(program, args)` without invoking a shell.
pub fn parse_editor_command(raw: &str) -> Result<(String, Vec<String>)> {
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

pub fn resolve_editor_command() -> Result<(String, Vec<String>)> {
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

pub async fn cmd_config(
    action: ConfigAction,
    base_dir: &Path,
    config_path: &Path,
    state_path: &Path,
) -> Result<ExitCode> {
    match action {
        ConfigAction::Init { force } => {
            let _lock = RunLock::acquire_anyhow(base_dir)?;
            if !is_missing(config_path)? && !force {
                return Err(anyhow!(
                    "{} already exists. Pass --force to overwrite.",
                    config_path.display()
                ));
            }
            let cfg = Config::default();
            save_new_config(config_path, &cfg)?;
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
            // never leaves a broken config.toml on disk. Pick a fresh filename so a previously kept
            // failed draft is never overwritten or merged into on PID reuse.
            let pid = std::process::id();
            let tmp_edit = (0u32..1000)
                .find_map(|n| {
                    let name = if n == 0 {
                        format!("config.tmp.{pid}.toml")
                    } else {
                        format!("config.tmp.{pid}.{n}.toml")
                    };
                    let candidate = base_dir.join(name);
                    std::fs::OpenOptions::new()
                        .write(true)
                        .create_new(true)
                        .open(&candidate)
                        .ok()
                        .map(|_| candidate)
                })
                .ok_or_else(|| {
                    anyhow!(
                        "Could not create a temporary config file in {}",
                        base_dir.display()
                    )
                })?;
            let mut guard = TempFileGuard(Some(tmp_edit.clone()));
            let original_bytes = if !is_missing(config_path)? {
                let bytes = std::fs::read(config_path).with_context(|| {
                    format!("Failed reading {} for editing", config_path.display())
                })?;
                save_config_text(&tmp_edit, &bytes)?;
                Some(bytes)
            } else {
                save_new_config(&tmp_edit, &Config::default())?;
                None
            };
            let starting_bytes = std::fs::read(&tmp_edit)?;

            let (prog, args) = resolve_editor_command()?;
            // Ctrl-C belongs to the editor while it is open, and must not lose the edit
            let mut shutdown = ShutdownSignal::new();
            let opened = Instant::now();
            let status = std::process::Command::new(&prog)
                .args(&args)
                .arg(&tmp_edit)
                .status()
                .with_context(|| format!("Failed launching editor {prog:?}"))?;
            // Discard any Ctrl-C handled inside the terminal editor before prompting.
            shutdown.drain();
            let is_changed = || {
                let now = std::fs::read(&tmp_edit).ok();
                now.as_deref()
                    .is_some_and(|bytes| bytes != starting_bytes.as_slice())
            };
            let edit_kept = format!(
                "config.toml was left as it was. Your edit is in {}",
                tmp_edit.display()
            );
            if !status.success() {
                let err = anyhow!("The editor ended with an error ({status})");
                if is_changed() {
                    guard.0 = None;
                    return Err(err.context(edit_kept));
                }
                return Err(err);
            }

            // Many editors hand the file to a window that is already open and return at once
            if !is_changed() && opened.elapsed() < Duration::from_secs(10) {
                println!(
                    "Edit and save the file in your editor, then press Enter here. (Ctrl-C to stop)"
                );
                let (done, enter) = tokio::sync::oneshot::channel();
                std::thread::spawn(move || {
                    let mut line = String::new();
                    let read = std::io::stdin().read_line(&mut line);
                    let _ = done.send(read.is_ok_and(|n| n > 0));
                });
                let pressed = tokio::select! {
                    pressed = enter => pressed.unwrap_or(false),
                    _ = shutdown.wait() => false,
                };
                if !pressed {
                    if is_changed() {
                        guard.0 = None;
                        return Err(anyhow!(
                            "config.toml was left as it was. Your edit is in {}",
                            tmp_edit.display()
                        ));
                    }
                    return Err(anyhow!("Cancelled"));
                }
            }
            if !is_changed() && original_bytes.is_some() {
                println!("Nothing was changed.");
                return Ok(ExitCode::SUCCESS);
            }

            let cfg = match load_config(&tmp_edit) {
                Ok(cfg) => cfg,
                Err(err) => {
                    guard.0 = None;
                    return Err(err.context(format!(
                        "config.toml was left as it was, because your edit has a mistake. Your edit is in {}",
                        tmp_edit.display()
                    )));
                }
            };

            // From here on the edit is only deleted once it is saved
            guard.0 = None;
            let _lock = RunLock::acquire_anyhow(base_dir).context(edit_kept.clone())?;
            let current_bytes = if !is_missing(config_path)? {
                Some(std::fs::read(config_path).with_context(|| {
                    format!("Failed re-reading {} before save", config_path.display())
                })?)
            } else {
                None
            };
            if current_bytes != original_bytes {
                return Err(anyhow!(
                    "config.toml was modified by another command while your editor was open, so it was left alone. Your edit is in {}",
                    tmp_edit.display()
                ));
            }
            let edited = std::fs::read(&tmp_edit)
                .with_context(|| format!("Failed reading {}", tmp_edit.display()))?;
            save_config_text(config_path, &edited).context(edit_kept)?;
            let _ = std::fs::remove_file(&tmp_edit);
            println!("Config validated & saved ({} targets).", cfg.targets.len());

            let mut state = load_state(state_path)?;
            let mut log = Logger::new(None);
            sync_schedule_if_needed(&cfg, &mut state, state_path, base_dir, &mut log, true);
            Ok(ExitCode::SUCCESS)
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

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
}
