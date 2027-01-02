//! Runs that nobody watches: the retries of a scheduled run, and the daemon that is its own scheduler.

use crate::LOGIN_SECS;
use crate::alerts::{Alert, Audience, alert_without_config, send_alert};
use crate::config::{load_config, load_state};
use crate::lock::{LockError, RunLock};
use crate::log::Logger;
use crate::run::{CycleOutcome, RunOptions, run_once};
use crate::signals::ShutdownSignal;
use crate::sync::sync_schedule_if_needed;
use anyhow::Result;
use jiff::{SignedDuration, ZonedDateTime, civil::Date};
use std::path::Path;
use std::process::ExitCode;
use std::time::{Duration, Instant, SystemTime};
use tokio::time::sleep;

fn file_stamp(path: &Path) -> Option<(SystemTime, u64)> {
    let meta = std::fs::metadata(path).ok()?;
    Some((meta.modified().ok()?, meta.len()))
}

/// Computes the exact local `ZonedDateTime` of the next occurrence of `HH:MM:00` strictly after `now`.
pub fn next_run_datetime(now: &ZonedDateTime, hour: u8, minute: u8) -> ZonedDateTime {
    let tz = now.time_zone();
    let resolve_day = |date: Date| -> Option<ZonedDateTime> {
        let dt = date.at(hour as i8, minute as i8, 0, 0);
        tz.to_ambiguous_zoned_datetime(dt).compatible().ok()
    };

    let today = now.date();
    resolve_day(today)
        .filter(|dt| dt.timestamp() > now.timestamp())
        .or_else(|| today.tomorrow().ok().and_then(resolve_day))
        .unwrap_or_else(|| {
            now.checked_add(SignedDuration::from_hours(24))
                .unwrap_or_else(|_| now.clone())
        })
}

/// The moment before today starts, so that every time of today comes after it.
pub fn day_start(now: &ZonedDateTime) -> ZonedDateTime {
    let start = now.start_of_day().unwrap_or_else(|_| now.clone());
    start
        .checked_sub(SignedDuration::from_secs(1))
        .unwrap_or(start)
}

/// Computes the remaining wall-clock duration until `target_dt`, returning `None` if already reached.
pub fn remaining_until(now: &ZonedDateTime, target_dt: &ZonedDateTime) -> Option<Duration> {
    let diff = now.duration_until(target_dt);
    if diff.is_negative() || diff.is_zero() {
        return None;
    }
    let millis = diff.as_millis().max(1) as u64;
    Some(Duration::from_millis(millis))
}

/// Whether today's send time is still to come. A run at sign-in only catches up what was missed.
fn is_too_early(now: &ZonedDateTime, hour: u8, minute: u8) -> bool {
    let cutoff = now
        .checked_add(SignedDuration::from_secs(10))
        .unwrap_or_else(|_| now.clone());
    next_run_datetime(&day_start(now), hour, minute).timestamp() > cutoff.timestamp()
}

/// Waits until no other tiktok-streak command is open. A scheduled run that gave up at once because
/// of an open login window or `list` would skip the whole day.
pub async fn wait_for_lock(
    base_dir: &Path,
    limit: Duration,
    tag: &str,
    log: &mut Logger,
) -> std::result::Result<RunLock, LockError> {
    let start = Instant::now();
    let mut announced = false;
    loop {
        match RunLock::acquire(base_dir) {
            Err(LockError::AlreadyHeld) if start.elapsed() < limit => {
                if !announced {
                    log.info(&format!(
                        "[{tag}] Waiting for another tiktok-streak command to finish."
                    ));
                    announced = true;
                }
                sleep(Duration::from_secs(2)).await;
            }
            result => return result,
        }
    }
}

/// Runs today's sends, retrying per `schedule.retry_count`. Used by the daemon and by scheduled
/// runs, because Task Scheduler, launchd and cron don't rerun a program that exits with an error.
#[allow(clippy::too_many_arguments)]
pub async fn run_with_retries(
    base_dir: &Path,
    config_path: &Path,
    state_path: &Path,
    profile_dir: &Path,
    mut initial_lock: Option<RunLock>,
    sync_schedule: bool,
    verbose: bool,
    tag: &str,
    log: &mut Logger,
    shutdown: &mut ShutdownSignal,
) -> CycleOutcome {
    log.new_cycle();
    let mut attempt = 1u32;
    let to = Audience::away(base_dir);
    let mut last_alert = None;

    loop {
        let lock = match initial_lock.take() {
            Some(l) => l,
            None => match RunLock::acquire(base_dir) {
                Ok(l) => l,
                Err(LockError::AlreadyHeld) => {
                    let run_timeout = load_config(config_path)
                        .map(|c| c.behavior.run_timeout_secs)
                        .unwrap_or(180);
                    let wait = Duration::from_secs(run_timeout + LOGIN_SECS);
                    let waited = tokio::select! {
                        res = wait_for_lock(base_dir, wait, tag, log) => res,
                        _ = shutdown.wait() => return CycleOutcome::Shutdown,
                    };
                    match waited {
                        Ok(lock) => lock,
                        Err(err) => {
                            let msg = format!("Could not run today's sends: {err}");
                            alert_without_config(config_path, &msg, to, log).await;
                            return CycleOutcome::Failed;
                        }
                    }
                }
                Err(LockError::Io(err)) => {
                    let msg = format!("Could not run today's sends: {err:#}");
                    alert_without_config(config_path, &msg, to, log).await;
                    return CycleOutcome::Failed;
                }
            },
        };

        let cfg = match load_config(config_path) {
            Ok(c) => c,
            Err(err) => {
                let msg = format!("[{tag}] Config error: {err:#}");
                alert_without_config(config_path, &msg, to, log).await;
                return CycleOutcome::Failed;
            }
        };

        let mut state = match load_state(state_path) {
            Ok(s) => s,
            Err(err) => {
                let msg = format!("{err:#}");
                log.error(&msg);
                send_alert(&cfg, &Alert::failure(&msg), to, log).await;
                return CycleOutcome::Failed;
            }
        };

        if attempt == 1 && sync_schedule {
            sync_schedule_if_needed(&cfg, &mut state, state_path, base_dir, log, false);
        }

        // Switched off while this run waited. The daemon doesn't use that setting.
        if tag == "RUN" && !cfg.schedule.enabled {
            log.info("[RUN] Nothing was sent, because `schedule.enabled` is false.");
            return CycleOutcome::Completed;
        }

        if let Ok((hour, minute)) = cfg.schedule.parse_hh_mm()
            && is_too_early(&ZonedDateTime::now(), hour, minute)
        {
            if attempt == 1 {
                Logger::show(&format!(
                    "Today's messages are due at {hour:02}:{minute:02}."
                ));
                return CycleOutcome::Completed;
            }
            // Midnight has passed, and the new day gets its own run
            if let Some(alert) = last_alert {
                send_alert(&cfg, &alert, to, log).await;
            }
            return CycleOutcome::Failed;
        }
        let max_attempts = u32::from(cfg.schedule.retry_count) + 1;
        let retry_wait = Duration::from_secs(u64::from(cfg.schedule.retry_interval_mins) * 60);

        let opts = RunOptions {
            verbose,
            ..Default::default()
        };
        let (outcome, alert) = run_once(
            &cfg,
            &mut state,
            state_path,
            profile_dir,
            opts,
            log,
            shutdown,
        )
        .await;

        // The next attempt may still get it done, so only the last one is worth an alert
        if outcome != CycleOutcome::Failed || attempt >= max_attempts {
            if let Some(alert) = alert {
                send_alert(&cfg, &alert, to, log).await;
            }
            return outcome;
        }
        last_alert = alert;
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
        attempt += 1;
    }
}

pub async fn cmd_daemon(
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
    // The next send time is counted from when the last run started. One that comes up while a run is
    // still going, or retrying, then follows right after it instead of being skipped.
    let mut since = ZonedDateTime::now();
    let mut minutes = 0u32;
    // Ending here would only make Docker start it again, and alert again, without end
    let initial_cfg = loop {
        match load_config(config_path) {
            Ok(cfg) => break cfg,
            // Every hour, in case the alert did not get through
            Err(err) if minutes.is_multiple_of(60) => {
                let msg = format!("[DAEMON] Config error: {err:#}");
                let to = Audience::away(base_dir);
                alert_without_config(config_path, &msg, to, &mut log).await;
                log.info("[DAEMON] Waiting until the config is fixed.");
            }
            Err(_) => {}
        }
        tokio::select! {
            _ = sleep(Duration::from_secs(60)) => minutes += 1,
            _ = shutdown.wait() => return Ok(ExitCode::SUCCESS),
        }
    };
    let mut last_valid_hhmm = initial_cfg.schedule.parse_hh_mm()?;

    log.info(&format!(
        "[DAEMON] Started (dir={}, schedule={}, run_on_boot={}).",
        base_dir.display(),
        initial_cfg.schedule.time,
        initial_cfg.schedule.run_on_boot
    ));

    let mut outcome = CycleOutcome::Completed;
    if !no_startup_run && initial_cfg.schedule.run_on_boot {
        since = ZonedDateTime::now();
        outcome = run_with_retries(
            base_dir,
            config_path,
            state_path,
            profile_dir,
            None,
            false,
            verbose,
            "DAEMON",
            &mut log,
            &mut shutdown,
        )
        .await;
    }

    let mut warned_bad_cfg = false;
    loop {
        // After a failed run it tries again every hour until the day is over
        let try_again_at = match outcome {
            CycleOutcome::Shutdown => return Ok(ExitCode::SUCCESS),
            CycleOutcome::Completed => None,
            CycleOutcome::Failed | CycleOutcome::NeedsUser => ZonedDateTime::now()
                .checked_add(SignedDuration::from_hours(1))
                .ok(),
        };
        let mut cfg_stamp = file_stamp(config_path);
        match load_config(config_path).and_then(|c| c.schedule.parse_hh_mm()) {
            Ok(hhmm) => {
                if hhmm != last_valid_hhmm {
                    log.info(&format!(
                        "[DAEMON] Picked up updated schedule time {:02}:{:02}.",
                        hhmm.0, hhmm.1
                    ));
                    last_valid_hhmm = hhmm;
                    // The new time may already have passed today, before the old one came
                    since = day_start(&ZonedDateTime::now());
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
        // The clock was set back by days since the last run
        let now = ZonedDateTime::now();
        if now.duration_until(&since) > SignedDuration::from_hours(1) {
            since = now.clone();
        }
        let daily_dt = next_run_datetime(&since, hour, minute);
        let (target_dt, is_retry) = match try_again_at {
            Some(at) if at.timestamp() < daily_dt.timestamp() && at.date() == now.date() => {
                (at, true)
            }
            _ => (daily_dt, false),
        };
        let total_wait =
            remaining_until(&ZonedDateTime::now(), &target_dt).unwrap_or(Duration::ZERO);
        let kind = if is_retry { "Next retry" } else { "Next run" };
        log.info(&format!(
            "[DAEMON] {kind} scheduled for {:02}:{:02} local time (sleeping {}m {}s).",
            target_dt.hour(),
            target_dt.minute(),
            total_wait.as_secs() / 60,
            total_wait.as_secs() % 60
        ));

        // Sleep in bounded 60s chunks against fixed `target_dt` so timer jitter, host suspend,
        // or NTP forward jumps never roll over and skip today's run, while config edits apply quickly.
        let mut target_changed = false;
        while let Some(remaining) = remaining_until(&ZonedDateTime::now(), &target_dt) {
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
            let after_sleep = remaining_until(&ZonedDateTime::now(), &target_dt);
            let clock_was_set_back =
                after_sleep.is_some_and(|r| r > Duration::from_secs(26 * 3600));
            let now_stamp = file_stamp(config_path);
            let time_was_changed = if after_sleep.is_some_and(|r| r > Duration::from_secs(60))
                && now_stamp != cfg_stamp
            {
                cfg_stamp = now_stamp;
                load_config(config_path)
                    .and_then(|c| c.schedule.parse_hh_mm())
                    .is_ok_and(|hhmm| hhmm != last_valid_hhmm)
            } else {
                false
            };
            if clock_was_set_back || time_was_changed {
                target_changed = true;
                break;
            }
        }

        if target_changed {
            continue;
        }

        since = ZonedDateTime::now();
        outcome = run_with_retries(
            base_dir,
            config_path,
            state_path,
            profile_dir,
            None,
            false,
            verbose,
            "DAEMON",
            &mut log,
            &mut shutdown,
        )
        .await;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn computes_duration_until_next_local_schedule_time_and_handles_overshoot() {
        let tz = jiff::tz::TimeZone::system();
        let morning = tz
            .to_ambiguous_zoned_datetime(jiff::civil::date(2026, 6, 15).at(8, 0, 0, 0))
            .compatible()
            .unwrap();
        let target_same = next_run_datetime(&morning, 9, 30);
        assert_eq!(
            remaining_until(&morning, &target_same).unwrap().as_secs(),
            90 * 60
        );

        let target_next = next_run_datetime(&morning, 0, 0);
        assert_eq!(
            remaining_until(&morning, &target_next).unwrap().as_secs(),
            16 * 3600
        );

        // Exact boundary schedules for tomorrow (never 0s spin)
        let target_exact = next_run_datetime(&morning, 8, 0);
        assert_eq!(
            remaining_until(&morning, &target_exact).unwrap().as_secs(),
            24 * 3600
        );

        // Timer jitter or suspend overshoot past target_dt immediately triggers (never rolls to tomorrow)
        let after_target = target_same
            .checked_add(SignedDuration::from_millis(50))
            .unwrap();
        assert!(remaining_until(&after_target, &target_same).is_none());
    }

    #[tokio::test(start_paused = true)]
    async fn a_failed_run_is_tried_again_as_often_as_configured() {
        let dir = std::env::temp_dir().join(format!("ts_retries_{}", std::process::id()));
        let _ = std::fs::create_dir_all(&dir);
        let (config, state, log) = (
            dir.join("config.toml"),
            dir.join("state.json"),
            dir.join("log"),
        );
        let text = "[schedule]\nretry_count = 2\nretry_interval_mins = 60\n[behavior]\n\
             browser_path = \"/not/here\"\n[[targets]]\nlabel = \"A\"\nuser_id = \"1\"\n";
        std::fs::write(&config, text).unwrap();
        let outcome = run_with_retries(
            &dir,
            &config,
            &state,
            &dir.join(".profile"),
            None,
            false,
            false,
            "RUN",
            &mut Logger::new(Some(&log)),
            &mut ShutdownSignal::new(),
        )
        .await;
        let log = std::fs::read_to_string(log).unwrap();
        let _ = std::fs::remove_dir_all(&dir);
        assert_eq!(outcome, CycleOutcome::Failed);
        assert_eq!(log.matches("Run failed").count(), 3, "{log}");
    }

    #[test]
    fn daemon_never_skips_a_send_time_that_passes_during_a_run_or_a_time_change() {
        let tz = jiff::tz::TimeZone::system();
        let at = |d: i8, h: i8, m: i8| {
            tz.to_ambiguous_zoned_datetime(jiff::civil::date(2026, 6, d).at(h, m, 30, 0))
                .compatible()
                .unwrap()
        };
        // Started at 23:58 and still going at 00:01: counted from the start, 00:01 is next
        let next = next_run_datetime(&at(15, 23, 58), 0, 1);
        assert!(next.timestamp() < at(16, 0, 1).timestamp());
        // 21:00 becomes 09:00 at 10:00, before today's send: 09:00 of today is due right away
        let t10 = at(15, 10, 0);
        let next = next_run_datetime(&day_start(&t10), 9, 0);
        assert!(remaining_until(&t10, &next).is_none());
        assert_eq!(next.date(), t10.date());
        let midnight = next_run_datetime(&day_start(&t10), 0, 0);
        assert_eq!((midnight.date(), midnight.hour()), (at(15, 1, 0).date(), 0));
    }
}
