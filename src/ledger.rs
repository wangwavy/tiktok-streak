//! What `state.json` says about the sends of a run.

use crate::config::{SentRecord, State, Target, local_now_parts, save_state};
use crate::tiktok;
use anyhow::{Context, Result};
use std::collections::BTreeMap;
use std::path::Path;

/// Keeps `state.json` truthful about sends while a run is going on. A send goes on record as
/// unconfirmed before it is clicked, so a crash, timeout or failed check can't lead to a duplicate.
pub struct SendLedger<'a> {
    pub state: &'a mut State,
    pub path: &'a Path,
    /// Records as they were before this run, put back when TikTok says a message was not sent.
    pub before: BTreeMap<String, Option<SentRecord>>,
    /// Sends clicked in this run without a result yet, as state key -> (label, click_time).
    pub clicked: BTreeMap<String, (String, String)>,
    /// With `--force` nobody looked whether an earlier unconfirmed message did arrive.
    pub forced: bool,
}

impl<'a> SendLedger<'a> {
    pub fn new(state: &'a mut State, path: &'a Path, forced: bool) -> Self {
        Self {
            state,
            path,
            forced,
            before: BTreeMap::new(),
            clicked: BTreeMap::new(),
        }
    }

    /// The send button is about to be clicked. On an error it must not be, and all in-memory
    /// mutations are rolled back so callers never treat an unclicked target as unconfirmed.
    pub fn sending(&mut self, target: &Target, message: &str, anchors: Vec<String>) -> Result<()> {
        let key = target.state_key();
        let (date, time) = local_now_parts();
        // A `--force` resend must not make a target due again that already got today's message
        if let Some(rec) = self.state.sent.get(&key)
            && rec.confirmed
            && rec.is_for(&date)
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
            Some(r) if !r.confirmed && r.is_for(&date) && !self.forced => None,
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
    pub fn confirmed(&mut self, target: &Target, message: &str, flush: bool) -> Result<()> {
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
    pub fn unconfirmed(&self) -> Vec<&str> {
        self.clicked.values().map(|(l, _)| l.as_str()).collect()
    }

    /// Whether this specific target was sent in this run and is still unconfirmed.
    pub fn is_unconfirmed(&self, target: &Target) -> bool {
        self.clicked.contains_key(&target.state_key())
    }

    /// The message certainly did not go out, so the target is due again.
    pub fn not_sent(&mut self, target: &Target, flush: bool) -> Result<()> {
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

    /// The handle of a friend in lower case, as TikTok showed it last or as the config has it.
    pub fn handle(&self, target: &Target) -> Option<String> {
        if target.is_group {
            return None;
        }
        let seen = target.id().and_then(|id| self.state.handles.get(id));
        seen.map(String::as_str)
            .or(target.handle())
            .map(str::to_lowercase)
    }

    /// The label of a group and the title that its chat had last. The label counts too, because it is
    /// what the user can change when the title is another one now. A friend has none.
    pub fn titles(&self, target: &Target) -> Vec<String> {
        if !target.is_group {
            return vec![];
        }
        let seen = target.id().and_then(|id| self.state.handles.get(id));
        seen.into_iter().chain([&target.label]).cloned().collect()
    }

    /// What tells from now on that the chat of this friend or group is open.
    pub fn remember(&mut self, target: &Target, handle_or_title: &str) {
        if let Some(id) = target.id() {
            self.state.handles.insert(id.into(), handle_or_title.into());
        }
    }

    pub fn flush(&self) -> Result<()> {
        save_state(self.path, self.state)
    }
}

/// What to look for in the chat before sending, when an earlier run today sent without confirmation.
pub fn recheck_for(state: &State, target: &Target, today: &str) -> Option<tiktok::Recheck> {
    state
        .sent
        .get(&target.state_key())
        .filter(|r| r.is_for(today) && !r.confirmed)
        .map(|r| tiktok::Recheck {
            message: r.message.clone(),
            anchors: r.anchors.clone(),
        })
}

pub fn unconfirmed_note(reason: &str) -> String {
    format!("may have been sent, not confirmed: {reason}")
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::{load_state, local_snapshot};
    use crate::tests::sample_targets;

    #[test]
    fn ledger_records_sends_before_they_are_confirmed_and_forgets_failed_ones() {
        let dir = std::env::temp_dir().join(format!("ts_ledger_{}", std::process::id()));
        let _ = std::fs::create_dir_all(&dir);
        let path = dir.join("state.json");
        let targets = sample_targets();
        let (sent, rejected, pending) = (&targets[0], &targets[1], &targets[3]);
        let today = local_snapshot().date;

        let mut state = State::default();
        let mut ledger = SendLedger::new(&mut state, &path, false);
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
        let mut ledger2 = SendLedger::new(&mut state2, &path, false);
        ledger2.sending(pending, "🔥", vec![]).unwrap();
        ledger2.not_sent(pending, true).unwrap();
        assert!(!ledger2.state.sent.contains_key(&pending.state_key()));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_forced_resend_that_fails_keeps_the_record_of_the_earlier_one() {
        // Nobody looked whether the first message arrived, so the next run has to
        let path = std::env::temp_dir().join(format!("ts_forced_{}.json", std::process::id()));
        let target = &sample_targets()[0];
        let mut state = State::default();
        SendLedger::new(&mut state, &path, false)
            .sending(target, "🔥", vec!["dom:1".into()])
            .unwrap();
        let mut ledger = SendLedger::new(&mut state, &path, true);
        ledger.sending(target, "again", vec![]).unwrap();
        ledger.not_sent(target, true).unwrap();
        let _ = std::fs::remove_file(&path);
        assert_eq!(state.sent[&target.state_key()].anchors, ["dom:1"]);
    }

    #[test]
    fn the_label_of_a_group_counts_although_an_older_title_is_remembered() {
        let targets = sample_targets();
        let friend = targets.iter().find(|t| !t.is_group).unwrap();
        let mut group = friend.clone();
        group.is_group = true;
        group.user_id = None;
        group.conversation_id = Some("7000000000000000009".into());
        group.label = "New title".into();
        let mut state = State::default();
        let mut ledger = SendLedger::new(&mut state, Path::new(""), false);
        assert_eq!(ledger.titles(&group), ["New title"]);
        ledger.remember(&group, "Old title");
        assert_eq!(ledger.titles(&group), ["Old title", "New title"]);
        assert!(ledger.titles(friend).is_empty());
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

        let mut ledger = SendLedger::new(&mut state, &path, false);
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
        let mut ledger = SendLedger::new(&mut state, Path::new("/no/such/dir/state.json"), false);
        assert!(ledger.sending(other, "🔥", vec![]).is_err());
        assert!(!ledger.is_unconfirmed(other));
        assert!(ledger.unconfirmed().is_empty());
        assert!(!ledger.state.sent.contains_key(&other.state_key()));
        let _ = std::fs::remove_dir_all(&dir);
    }
}
