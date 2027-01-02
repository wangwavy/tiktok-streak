//! Signing in, and the saved session.

use crate::LOGIN_SECS;
use crate::cdp::BrowserSession;
use crate::config::{load_or_default_config, load_state};
use crate::log::Logger;
use crate::signals::ShutdownSignal;
use crate::sync::sync_schedule_if_needed;
use crate::tiktok;
use anyhow::{Context, Result, anyhow};
use std::path::Path;
use std::process::ExitCode;
use std::time::{Duration, Instant};
use tokio::time::sleep;

pub fn clear_profile(profile_dir: &Path) -> Result<()> {
    if profile_dir.exists() {
        std::fs::remove_dir_all(profile_dir)
            .with_context(|| format!("Failed to remove {}", profile_dir.display()))?;
        println!("Cleared saved browser session ({}).", profile_dir.display());
    } else {
        println!("No saved browser session found.");
    }
    Ok(())
}

/// Puts the sign-in back that `relogin` sets aside. It is only still there if `relogin` did not get
/// to a new one, also when it was killed.
pub fn put_back_old_profile(profile_dir: &Path) -> Result<()> {
    let old = profile_dir.with_file_name(".profile.old");
    if !old.exists() {
        return Ok(());
    }
    if profile_dir.exists() {
        std::fs::remove_dir_all(profile_dir)
            .with_context(|| format!("Your earlier sign-in is still in {}", old.display()))?;
    }
    std::fs::rename(&old, profile_dir)
        .with_context(|| format!("Your earlier sign-in is still in {}", old.display()))
}

/// Removes what `put_back_old_profile` would put back, once there is a new sign-in.
fn discard_old_profile(profile_dir: &Path) -> Result<()> {
    let old = profile_dir.with_file_name(".profile.old");
    if !old.exists() {
        return Ok(());
    }
    // Under another name first, so that a half deleted one is never put back
    let gone = profile_dir.with_file_name(".profile.tmp.old");
    let _ = std::fs::remove_dir_all(&gone);
    std::fs::rename(&old, &gone).with_context(|| format!("Failed to remove {}", old.display()))?;
    if let Err(err) = std::fs::remove_dir_all(&gone) {
        eprintln!(
            "Warning: could not finish removing previous session folder {}: {err}",
            gone.display()
        );
    }
    Ok(())
}

pub async fn cmd_login(
    base_dir: &Path,
    config_path: &Path,
    state_path: &Path,
    profile_dir: &Path,
) -> Result<ExitCode> {
    let cfg = load_or_default_config(config_path)?;
    let mut shutdown = ShutdownSignal::new();
    println!("Opening browser at https://www.tiktok.com ...");
    println!(
        "Sign in manually (complete any 2FA / verification). Window closes automatically once logged in."
    );

    let launch = BrowserSession::launch(
        profile_dir,
        false,
        cfg.behavior.browser_path.as_deref(),
        false,
    );
    let mut browser = tokio::select! {
        browser = launch => browser?,
        _ = shutdown.wait() => return Err(anyhow!("Interrupted")),
    };

    let login = async {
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
        let deadline = Instant::now() + Duration::from_secs(LOGIN_SECS);
        let mut logged_in = false;
        let mut errors = 0;
        while Instant::now() < deadline {
            if browser.is_browser_exited() {
                break;
            }
            sleep(Duration::from_millis(800)).await;
            let session = match browser.tiktok_session().await {
                Ok(session) => session,
                // A tab that was closed never answers again
                Err(err) if errors == 4 => return Err(err.context("Lost the sign-in window")),
                Err(_) => {
                    errors += 1;
                    continue;
                }
            };
            errors = 0;
            if session.is_some()
                && (session != old_session
                    || tiktok::inbox_is_open(&mut browser).await.unwrap_or(false))
            {
                sleep(Duration::from_millis(1200)).await;
                logged_in = true;
                break;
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
    };
    // Also after Ctrl-C the browser gets to save a sign-in that was just made
    let login_res: Result<(bool, Option<String>)> = tokio::select! {
        res = login => res,
        _ = shutdown.wait() => Ok((false, None)),
    };

    let closed = browser.close(true).await;
    let (logged_in, handle) = login_res?;
    if logged_in && !closed {
        eprintln!(
            "The browser did not close by itself, so the sign-in may not be saved. Check it with `tiktok-streak status`."
        );
    }

    if logged_in {
        // Also after `login`, when a `relogin` before it was killed: the next run would put the old
        // one back over the new one
        discard_old_profile(profile_dir)?;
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn profile_restore_and_discard_handle_interrupted_relogin() {
        let dir = std::env::temp_dir().join(format!("ts_login_prof_{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(dir.join(".profile")).unwrap();
        std::fs::create_dir_all(dir.join(".profile.old")).unwrap();
        std::fs::write(dir.join(".profile/state"), "half").unwrap();
        std::fs::write(dir.join(".profile.old/state"), "good").unwrap();

        let profile = dir.join(".profile");
        put_back_old_profile(&profile).unwrap();
        assert_eq!(
            std::fs::read_to_string(profile.join("state")).unwrap(),
            "good"
        );
        assert!(!dir.join(".profile.old").exists());

        std::fs::create_dir_all(dir.join(".profile.old")).unwrap();
        std::fs::write(dir.join(".profile.old/state"), "stale").unwrap();
        discard_old_profile(&profile).unwrap();
        assert!(!dir.join(".profile.old").exists());
        assert!(!dir.join(".profile.tmp.old").exists());
        let _ = std::fs::remove_dir_all(&dir);
    }
}
