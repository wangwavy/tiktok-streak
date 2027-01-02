//! One run: who is due, sending to them, and what came of it.

use crate::alerts::Alert;
use crate::cdp::BrowserSession;
use crate::config::{
    self, Config, LocalClockSnapshot, State, Target, local_snapshot, save_state, weekday_short,
};
use crate::ledger::{SendLedger, recheck_for, unconfirmed_note};
use crate::log::Logger;
use crate::login::put_back_old_profile;
use crate::signals::ShutdownSignal;
use crate::tiktok;
use anyhow::{Context, Result, anyhow};
use std::path::Path;
use std::process::ExitCode;
use std::time::{Duration, Instant};
use tokio::time::timeout;

#[derive(Debug, PartialEq, Eq)]
pub enum CycleOutcome {
    Completed,
    Failed,
    /// Failed in a way that only the user can fix, so there is no use in trying again soon.
    NeedsUser,
    Shutdown,
}

impl CycleOutcome {
    pub fn exit_code(self) -> ExitCode {
        if self == Self::Completed {
            ExitCode::SUCCESS
        } else {
            ExitCode::FAILURE
        }
    }
}

/// The profile has no session, so no run can work before the user signs in.
#[derive(Debug)]
struct NoSession;

impl std::fmt::Display for NoSession {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            f,
            "No TikTok session cookie found. Run `tiktok-streak login` first."
        )
    }
}

impl std::error::Error for NoSession {}

/// What `run` was asked for on the command line.
#[derive(Clone, Copy, Default)]
pub struct RunOptions<'a> {
    pub headed: bool,
    pub force: bool,
    /// Indices of the targets to send to, or `None` for all.
    pub only: Option<&'a [usize]>,
    pub message: Option<&'a str>,
    pub verbose: bool,
}

pub struct RunReport {
    pub outcome: CycleOutcome,
    pub alert: Option<Alert>,
}

/// Who gets a message in this run, and why the others don't.
pub struct Selection {
    pub due: Vec<Target>,
    pub already_sent: usize,
    pub off_day: usize,
    pub notes: Vec<String>,
}

pub fn select_due(
    cfg: &Config,
    state: &State,
    now: &LocalClockSnapshot,
    opts: &RunOptions,
) -> Selection {
    let mut picked = Selection {
        due: Vec::new(),
        already_sent: 0,
        off_day: 0,
        notes: Vec::new(),
    };
    for (i, t) in cfg.targets.iter().enumerate() {
        if !t.enabled || opts.only.is_some_and(|only| !only.contains(&i)) {
            continue;
        }
        if !opts.force && !t.is_scheduled_for_weekday(now.weekday) {
            picked.off_day += 1;
            if opts.verbose {
                picked.notes.push(format!(
                    "[SKIP] {} (not scheduled on {})",
                    t.label,
                    weekday_short(now.weekday)
                ));
            }
            continue;
        }
        match state.sent.get(&t.state_key()) {
            Some(r) if !opts.force && r.confirmed && r.is_for(&now.date) => {
                picked.already_sent += 1;
                picked.notes.push(format!(
                    "[SKIP] {} (already sent today at {})",
                    t.label, r.time
                ));
            }
            _ => picked.due.push(t.clone()),
        }
    }
    picked
}

/// One run with its time limit. The caller sends the alert, after the browser is closed and the limit
/// no longer counts, so a slow webhook can't turn a good run into a failed one.
pub async fn run_once(
    cfg: &Config,
    state: &mut State,
    state_path: &Path,
    profile_dir: &Path,
    opts: RunOptions<'_>,
    log: &mut Logger,
    shutdown: &mut ShutdownSignal,
) -> (CycleOutcome, Option<Alert>) {
    let limit = Duration::from_secs(cfg.behavior.run_timeout_secs);
    let run = timeout(
        limit,
        execute_run(cfg, state, state_path, profile_dir, opts, log),
    );
    let result = tokio::select! {
        result = run => result,
        _ = shutdown.wait() => {
            log.error("Interrupted by shutdown signal — closing cleanly.");
            return (CycleOutcome::Shutdown, None);
        }
    };
    let mut outcome = CycleOutcome::Failed;
    let error = match result {
        Ok(Ok(report)) => {
            return (report.outcome, report.alert);
        }
        Ok(Err(err)) => {
            if err.is::<NoSession>() {
                outcome = CycleOutcome::NeedsUser;
            }
            format!("Run failed: {err:#}")
        }
        Err(_) => format!("Run aborted after global timeout ({}s)", limit.as_secs()),
    };
    log.error(&error);
    (outcome, Some(Alert::failure(&error)))
}

pub async fn execute_run(
    cfg: &Config,
    state: &mut State,
    state_path: &Path,
    profile_dir: &Path,
    opts: RunOptions<'_>,
    log: &mut Logger,
) -> Result<RunReport> {
    let t_total = Instant::now();
    let headed = opts.headed || !cfg.behavior.headless;
    let (force, verbose) = (opts.force, opts.verbose);
    // Single clock snapshot avoids midnight date/weekday/ordinal skew.
    let snap = local_snapshot();
    let run_date = snap.date.clone();
    let day_seed = snap.ordinal;

    state.follow_changed_keys(&cfg.targets);
    let Selection {
        mut due,
        already_sent,
        off_day,
        notes,
    } = select_due(cfg, state, &snap, &opts);
    due.sort_by_key(|t| t.priority);
    let skipped = already_sent + off_day;

    if due.is_empty() {
        // Print to stdout only so hourly catch-up skips don't overwrite/spam last-run.log.
        for line in &notes {
            Logger::show(line);
        }
        if skipped > 0 {
            Logger::show(&format!(
                "No targets due today ({run_date}: {already_sent} already sent, {off_day} off-day). Use --force to override."
            ));
        } else if !cfg.targets.is_empty() {
            Logger::show("Nobody to message: every target asked for is paused.");
        } else {
            let msg =
                "There are no targets in config.toml. Add one with `tiktok-streak add @handle`.";
            log.error(msg);
            return Ok(RunReport {
                outcome: CycleOutcome::NeedsUser,
                alert: Some(Alert::failure(msg)),
            });
        }
        return Ok(RunReport {
            outcome: CycleOutcome::Completed,
            alert: None,
        });
    }

    for line in &notes {
        log.info(line);
    }

    // Without a writable state.json a retry would send everything again, so find out before sending
    save_state(state_path, state)?;

    put_back_old_profile(profile_dir)?;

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
        auth_aborted: bool,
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
            return Err(NoSession.into());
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
        let mut ledger = SendLedger::new(state, state_path, force);
        let mut specs: Vec<tiktok::BatchTargetSpec> = Vec::with_capacity(due.len());
        let mut messages: Vec<String> = Vec::with_capacity(due.len());
        let mut handles: Vec<Option<String>> = Vec::with_capacity(due.len());
        for (idx, t) in due.iter().enumerate() {
            let msg = pick_message(cfg, t, opts.message, idx, day_seed);
            handles.push(ledger.handle(t));
            let cid = t.conversation_id.as_deref().filter(|s| !s.is_empty());
            // Without a handle nothing proves whose chat is open, so that is found out first
            if let Some(cid) = cid.filter(|_| t.is_group || handles[idx].is_some()) {
                specs.push(tiktok::BatchTargetSpec {
                    idx,
                    cid: cid.to_string(),
                    message: msg.clone(),
                    handle: handles[idx].clone(),
                    titles: ledger.titles(t),
                    recheck: rechecks[idx].clone(),
                });
            } else {
                fallback_indices.push((idx, msg.clone()));
            }
            messages.push(msg);
        }

        // Pre-warm target #1's chat pane in parallel with inbox hydration via `?u=<first_uid>`
        // only when target #1 is a DM whose conversation_id actually belongs to that user_id. Your
        // own ID is in every DM, so a chat with yourself is opened the normal way.
        let preload_uid = specs.first().and_then(|first| {
            let t = due.get(first.idx)?;
            let uid = t.user_id.as_deref().filter(|_| !t.is_group)?;
            let is_theirs = config::is_valid_numeric_id(uid)
                && first.cid.split(':').filter(|part| *part == uid).count() == 1;
            is_theirs.then_some(uid)
        });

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
                        if target.is_group
                            && let Some((title, _)) = item.header.rsplit_once('|')
                            && !title.is_empty()
                            && title.to_lowercase() != target.label.to_lowercase()
                        {
                            ledger.remember(target, title);
                        }
                        batch_state_dirty = true;
                    }
                    "unconfirmed" => {
                        let err = unconfirmed_note(&item.error);
                        log.error(&format!("  [CHECK] {}: {err}", target.label));
                        failures.push((target.label.clone(), err));
                    }
                    "not_in_sidebar" | "not_opened" => {
                        // A first try can have put it on record without clicking send
                        ledger.not_sent(target, false)?;
                        batch_state_dirty = true;
                        if !target.is_group {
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
            // Chats that never open must not use up the time of the same others every hour
            let hour = jiff::ZonedDateTime::now().hour() as usize;
            let others = fallback_indices.len().max(1);
            fallback_indices.rotate_left(hour % others);
            for (pos, (idx, msg)) in fallback_indices.iter().enumerate() {
                let target = &due[*idx];
                let known = handles[*idx].clone();
                let result = tiktok::send_dm_via_uid_fallback(
                    &mut browser,
                    target,
                    &mut handles[*idx],
                    msg,
                    rechecks[*idx].as_ref(),
                    cfg.behavior.settle_ms,
                    cfg.behavior.verify_delivery,
                    cfg.behavior.max_retries,
                    verbose,
                    // A browser that hangs takes up to eight seconds to close
                    t_total + Duration::from_secs(cfg.behavior.run_timeout_secs.saturating_sub(9)),
                    &mut |anchors| ledger.sending(target, msg, anchors),
                )
                .await;
                if let Some(handle) = handles[*idx].as_deref().filter(|_| handles[*idx] != known) {
                    log.info(&format!("  [NOTE] {} is @{handle} on TikTok", target.label));
                    ledger.remember(target, handle);
                    ledger.flush()?;
                }
                match result {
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
                            auth_aborted = true;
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
            auth_aborted,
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
        auth_aborted,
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

    let ok = failures.is_empty();
    let alert = if !ok {
        Some(Alert {
            text: format!("⚠️ {summary}"),
            is_failure: true,
        })
    } else if cfg.notifications.notify_on_success {
        Some(Alert {
            text: format!("🔥 {summary}"),
            is_failure: false,
        })
    } else {
        None
    };
    let outcome = if ok {
        CycleOutcome::Completed
    } else if auth_aborted {
        CycleOutcome::NeedsUser
    } else {
        CycleOutcome::Failed
    };
    Ok(RunReport { outcome, alert })
}

pub fn pick_message(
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

#[cfg(test)]
mod tests {
    use super::*;
    use crate::tests::sample_targets;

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
    fn only_targets_that_are_due_get_a_message() {
        let cfg: Config = toml::from_str(
            r#"
            [[targets]]
            label = "Sent"
            user_id = "1"
            [[targets]]
            label = "Unconfirmed"
            user_id = "2"
            [[targets]]
            label = "Yesterday"
            user_id = "3"
            [[targets]]
            label = "Weekend"
            user_id = "4"
            days = ["sat", "sun"]
            [[targets]]
            label = "Paused"
            user_id = "5"
            enabled = false
            [[targets]]
            label = "New"
            user_id = "6"
            "#,
        )
        .unwrap();
        let state: State = serde_json::from_str(
            r#"{"sent":{
                "uid:1":{"label":"","date":"2027-01-04","time":"","message":""},
                "uid:2":{"label":"","date":"2027-01-04","time":"","message":"","confirmed":false},
                "uid:3":{"label":"","date":"2027-01-03","time":"","message":""}}}"#,
        )
        .unwrap();
        let monday = LocalClockSnapshot {
            date: "2027-01-04".into(),
            time: "00:01:00".into(),
            weekday: jiff::civil::Weekday::Monday,
            ordinal: 4,
        };
        let pick = |force, only: Option<&[usize]>| {
            let opts = RunOptions {
                force,
                only,
                ..Default::default()
            };
            let picked = select_due(&cfg, &state, &monday, &opts);
            let due: Vec<_> = picked.due.into_iter().map(|t| t.label).collect();
            (due.join(" "), picked.already_sent, picked.off_day)
        };
        assert_eq!(
            pick(false, None),
            ("Unconfirmed Yesterday New".into(), 1, 1)
        );
        let everybody = "Sent Unconfirmed Yesterday Weekend New";
        assert_eq!(pick(true, None), (everybody.into(), 0, 0));
        assert_eq!(pick(false, Some(&[0, 2])), ("Yesterday".into(), 1, 0));
        assert_eq!(pick(true, Some(&[4])), (String::new(), 0, 0));
    }
}
