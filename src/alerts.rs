//! Messages to Discord, Slack or ntfy about how a run went.

use crate::config::{
    Config, is_discord_webhook, is_slack_webhook, load_notifications_only,
    parse_discord_allowed_mentions,
};
use crate::log::Logger;
use serde_json::json;
use std::path::Path;
use std::time::Duration;

pub const DISCORD_MAX_CHARS: usize = 2000;

pub struct Alert {
    pub text: String,
    pub is_failure: bool,
}

impl Alert {
    pub fn failure(text: &str) -> Self {
        Self {
            text: format!("⚠️ TikTokStreak: {text}"),
            is_failure: true,
        }
    }
}

pub fn truncate_chars(text: &str, max_chars: usize) -> String {
    let count = text.chars().count();
    if count <= max_chars {
        return text.to_string();
    }
    let keep = max_chars.saturating_sub(3);
    let mut out: String = text.chars().take(keep).collect();
    out.push_str("...");
    out
}

pub fn build_discord_payload(mention: &str, text: &str, is_failure: bool) -> serde_json::Value {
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

pub fn slack_text(mention: &str, text: &str, is_failure: bool) -> String {
    // Slack reads these as the start of a link or a mention
    let text = text
        .replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;");
    if is_failure && !mention.is_empty() {
        format!("{mention} {text}")
    } else {
        text
    }
}

/// Who is told about a failure, besides the log.
#[derive(Clone, Copy)]
pub enum Audience<'a> {
    /// Somebody started this by hand, so every failure is sent.
    AtTheKeyboard,
    /// Runs on a schedule come back every hour, and one alert a day is enough. The folder is where
    /// the day of the last one is kept. The day is that of the run, which can go on past midnight.
    Away(&'a Path, jiff::civil::Date),
}

impl<'a> Audience<'a> {
    pub fn away(base_dir: &'a Path) -> Self {
        Self::Away(base_dir, jiff::ZonedDateTime::now().date())
    }
}

/// Logs an error that comes before the config is loaded, and sends the alert if the config still
/// tells where to.
pub async fn alert_without_config(
    config_path: &Path,
    msg: &str,
    to: Audience<'_>,
    log: &mut Logger,
) {
    log.error(msg);
    if let Some(cfg) = load_notifications_only(config_path) {
        send_alert(&cfg, &Alert::failure(msg), to, log).await;
    }
}

pub async fn send_alert(cfg: &Config, alert: &Alert, to: Audience<'_>, log: &mut Logger) {
    let last = match to {
        Audience::Away(dir, day) if alert.is_failure => {
            Some((dir.join(".last-alert"), day.to_string()))
        }
        _ => None,
    };
    if let Some((file, day)) = &last
        && std::fs::read_to_string(file).is_ok_and(|existing| existing.trim() >= day.as_str())
    {
        return;
    }
    // One that did not get through, because there is no internet for example, is tried again
    if send_webhook(cfg, alert, log).await
        && let Some((file, day)) = last
    {
        let should_write = std::fs::read_to_string(&file)
            .map(|existing| existing.trim() < day.as_str())
            .unwrap_or(true);
        if should_write {
            let tmp = file.with_extension(format!("tmp.{}", std::process::id()));
            if std::fs::write(&tmp, &day).is_ok() {
                if std::fs::rename(&tmp, &file).is_err() {
                    let _ = std::fs::remove_file(&tmp);
                }
            } else {
                let _ = std::fs::remove_file(&tmp);
            }
        }
    }
}

/// Returns whether the alert went out.
async fn send_webhook(cfg: &Config, alert: &Alert, log: &mut Logger) -> bool {
    let (text, is_failure) = (alert.text.as_str(), alert.is_failure);
    if is_failure && !cfg.notifications.notify_on_failure {
        return false;
    }
    let url = cfg.notifications.webhook_url.trim();
    if url.is_empty() {
        return false;
    }
    let client = match reqwest::Client::builder()
        .connect_timeout(Duration::from_secs(5))
        .timeout(Duration::from_secs(10))
        .redirect(reqwest::redirect::Policy::none())
        .build()
    {
        Ok(c) => c,
        Err(err) => {
            log.error(&format!(
                "[webhook] Failed to initialize HTTP client: {err}"
            ));
            return false;
        }
    };
    let res = if is_discord_webhook(url) {
        let payload = build_discord_payload(&cfg.notifications.mention, text, is_failure);
        client.post(url).json(&payload).send().await
    } else if is_slack_webhook(url) {
        let body = slack_text(&cfg.notifications.mention, text, is_failure);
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
            false
        }
        Err(_) => {
            log.error("[webhook] Delivery failed (network error; URL redacted)");
            false
        }
        Ok(_) => true,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn discord_payload_restricts_allowed_mentions_and_truncates_utf8_safely() {
        let long = "🔥".repeat(2500);
        let payload =
            build_discord_payload("<@12345> <@12345> <@&99> <@&99> @everyone", &long, true);
        let content = payload["content"].as_str().unwrap();
        assert!(content.chars().count() <= DISCORD_MAX_CHARS);
        assert!(content.ends_with("..."));
        assert_eq!(payload["allowed_mentions"]["parse"], json!([]));
        assert_eq!(payload["allowed_mentions"]["users"], json!(["12345"]));
        assert_eq!(payload["allowed_mentions"]["roles"], json!(["99"]));

        let success_payload = build_discord_payload("<@12345>", "ok @everyone", false);
        assert_eq!(success_payload["allowed_mentions"]["users"], json!([]));
    }

    #[tokio::test]
    async fn overnight_alert_does_not_overwrite_newer_day_marker() {
        let dir = std::env::temp_dir().join(format!("ts_alert_day_{}", std::process::id()));
        let _ = std::fs::create_dir_all(&dir);
        let marker = dir.join(".last-alert");
        std::fs::write(&marker, "2027-01-03").unwrap();
        let cfg = Config::default();
        let mut log = Logger::new(None);
        let day_before = jiff::civil::date(2027, 1, 2);
        send_alert(
            &cfg,
            &Alert::failure("old day"),
            Audience::Away(&dir, day_before),
            &mut log,
        )
        .await;
        assert_eq!(std::fs::read_to_string(&marker).unwrap(), "2027-01-03");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn slack_gets_names_as_plain_text() {
        let text = slack_text("<!here>", "Anna <3 & <!channel>", true);
        assert_eq!(text, "<!here> Anna &lt;3 &amp; &lt;!channel&gt;");
        assert_eq!(slack_text("<!here>", "ok", false), "ok");
    }
}
