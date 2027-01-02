//! Keeps the scheduled task in step with the config.

use crate::cdp;
use crate::config::{Config, ScheduleConfig, State, save_state};
use crate::log::Logger;
use crate::schedule::{self, Installed};
use anyhow::Result;
use std::path::{Path, PathBuf};

fn scheduled_exe(exe: &Path) -> PathBuf {
    if cfg!(target_os = "windows") {
        schedule::background_launcher(exe)
    } else {
        exe.to_path_buf()
    }
}

/// Installs the scheduled task and only then removes the one with the name from before, so a failure
/// never leaves the user without a schedule.
pub fn install_schedule(
    cfg: &Config,
    state: &mut State,
    state_path: &Path,
    base_dir: &Path,
    exe: &Path,
) -> Result<()> {
    let timeout_secs = cfg.behavior.run_timeout_secs;
    schedule::install_task(&cfg.schedule, exe, base_dir, timeout_secs)?;
    if let Err(err) = remove_renamed_task(cfg, state, base_dir) {
        // Without a signature the next run tries again. Until then both tasks run, and the one that
        // comes second has nothing left to do.
        state.schedule_signature = None;
        save_state(state_path, state)?;
        return Err(err.context(format!(
            "The task '{}' is installed, but the one with the earlier name could not be removed",
            cfg.schedule.task_name
        )));
    }
    let sig_exe = scheduled_exe(exe);
    state.schedule_signature = Some(cfg.schedule.signature(&sig_exe, base_dir, timeout_secs));
    state.installed_task_name = Some(cfg.schedule.task_name.clone());
    save_state(state_path, state)?;
    if let Some((key, value)) = cdp::browser_from_env()
        && cfg.behavior.browser_path.is_none()
    {
        Logger::show(&format!(
            "Scheduled runs may not see {key}. To use that browser there too, run `tiktok-streak config set behavior.browser_path \"{value}\"`."
        ));
    }
    Ok(())
}

/// Removes the task that was installed under another `schedule.task_name`, if it is this folder's.
pub fn remove_renamed_task(cfg: &Config, state: &State, base_dir: &Path) -> Result<bool> {
    // Every scheduler ignores upper and lower case in the name, so that would be the same task
    let Some(prev) = state
        .installed_task_name
        .as_deref()
        .filter(|prev| !prev.eq_ignore_ascii_case(&cfg.schedule.task_name))
    else {
        return Ok(false);
    };
    if schedule::installed_task(prev, base_dir)? != Installed::Ours {
        return Ok(false);
    }
    schedule::remove_task_by_name(prev)
}

pub fn sync_schedule_if_needed(
    cfg: &Config,
    state: &mut State,
    state_path: &Path,
    base_dir: &Path,
    log: &mut Logger,
    by_hand: bool,
) {
    if !cfg.schedule.enabled {
        let target_to_remove = state.installed_task_name.clone().or_else(|| {
            if by_hand {
                Some(cfg.schedule.task_name.clone())
            } else {
                None
            }
        });
        if let Some(prev_name) = target_to_remove {
            match schedule::installed_task(&prev_name, base_dir) {
                Ok(Installed::Ours) => {}
                Ok(Installed::Nothing) if state.installed_task_name.is_some() => {
                    state.schedule_signature = None;
                    state.installed_task_name = None;
                    let _ = save_state(state_path, state);
                    return;
                }
                Ok(_) => return,
                Err(err) => {
                    log.error(&format!("[SCHEDULE] Left the task alone. {err:#}"));
                    return;
                }
            }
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
    if cfg.targets.is_empty() {
        return;
    }

    let Ok(exe) = std::env::current_exe() else {
        return;
    };
    let sig_exe = scheduled_exe(&exe);
    let expected_sig = cfg
        .schedule
        .signature(&sig_exe, base_dir, cfg.behavior.run_timeout_secs);

    // The task itself can be gone: deleted by hand, or this folder came from another computer.
    // Looking takes a moment, so scheduled runs don't, and they could not run without it anyway.
    let is_up_to_date = state.schedule_signature.as_deref() == Some(expected_sig.as_str());
    if is_up_to_date && !by_hand {
        return;
    }
    // Another copy of the program, such as a debug build, doesn't take the task over by itself
    if let Some(installed) = state.schedule_signature.as_deref()
        && let Some(other_exe) = ScheduleConfig::signature_exe(installed, base_dir)
        && other_exe != sig_exe
        && other_exe.is_file()
        && installed
            == cfg
                .schedule
                .signature(other_exe, base_dir, cfg.behavior.run_timeout_secs)
    {
        return;
    }
    match schedule::installed_task(&cfg.schedule.task_name, base_dir) {
        Ok(Installed::OtherFolder(folder)) => {
            let note = schedule::other_folder_note(&cfg.schedule.task_name, &folder);
            log.info(&format!("[SCHEDULE] {note}"));
            return;
        }
        Ok(Installed::Nothing) => {}
        _ if is_up_to_date => return,
        Ok(Installed::Ours) => {}
        Err(err) => {
            log.error(&format!("[SCHEDULE] Left the task alone. {err:#}"));
            return;
        }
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

    match install_schedule(cfg, state, state_path, base_dir, &exe) {
        Ok(()) => {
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
