use crate::config::{ScheduleConfig, validate_task_name};
use anyhow::{Context, Result, anyhow};
use std::path::Path;
use std::process::Command;

pub fn platform_scheduler_name() -> &'static str {
    if cfg!(target_os = "windows") {
        "Windows Task Scheduler"
    } else if cfg!(target_os = "macos") {
        "macOS launchd"
    } else {
        "Linux systemd/cron"
    }
}

#[cfg_attr(not(any(target_os = "windows", target_os = "macos")), allow(dead_code))]
fn xml_escape(input: &str) -> String {
    let mut out = String::with_capacity(input.len());
    for ch in input.chars() {
        match ch {
            '&' => out.push_str("&amp;"),
            '<' => out.push_str("&lt;"),
            '>' => out.push_str("&gt;"),
            '"' => out.push_str("&quot;"),
            '\'' => out.push_str("&apos;"),
            _ => out.push(ch),
        }
    }
    out
}

/// Quotes a single argument according to Windows `CommandLineToArgvW` rules.
#[cfg_attr(not(target_os = "windows"), allow(dead_code))]
pub fn quote_windows_arg(arg: &str) -> String {
    let mut out = String::with_capacity(arg.len() + 2);
    out.push('"');
    let mut backslashes = 0usize;
    for ch in arg.chars() {
        if ch == '\\' {
            backslashes += 1;
        } else if ch == '"' {
            for _ in 0..(backslashes * 2 + 1) {
                out.push('\\');
            }
            out.push('"');
            backslashes = 0;
        } else {
            for _ in 0..backslashes {
                out.push('\\');
            }
            out.push(ch);
            backslashes = 0;
        }
    }
    for _ in 0..(backslashes * 2) {
        out.push('\\');
    }
    out.push('"');
    out
}

/// Quotes a single argument for POSIX shells (`cron`, `/bin/sh`), rejecting newlines.
#[cfg_attr(not(all(unix, not(target_os = "macos"))), allow(dead_code))]
pub fn quote_posix_arg(arg: &str) -> Result<String> {
    if arg.contains('\n') || arg.contains('\r') || arg.contains('\0') {
        return Err(anyhow!(
            "Path/argument cannot contain newlines or NUL bytes: {arg:?}"
        ));
    }
    let mut out = String::with_capacity(arg.len() + 2);
    out.push('\'');
    for ch in arg.chars() {
        if ch == '\'' {
            out.push_str("'\\''");
        } else {
            out.push(ch);
        }
    }
    out.push('\'');
    Ok(out)
}

/// Escapes a raw absolute path for systemd `WorkingDirectory=` (no quotes, `%` -> `%%`).
#[cfg_attr(not(all(unix, not(target_os = "macos"))), allow(dead_code))]
pub fn escape_systemd_path(path: &str) -> Result<String> {
    if path.contains('\n') || path.contains('\r') || path.contains('\0') {
        return Err(anyhow!(
            "Systemd path cannot contain newlines or NUL bytes: {path:?}"
        ));
    }
    if !path.starts_with('/') {
        return Err(anyhow!(
            "Systemd WorkingDirectory must be an absolute path: {path:?}"
        ));
    }
    if path.ends_with('\\') || path.trim() != path {
        return Err(anyhow!(
            "Systemd WorkingDirectory cannot end with '\\' or have surrounding whitespace: {path:?}"
        ));
    }
    Ok(path.replace('%', "%%"))
}

/// Quotes a single argument for systemd `ExecStart=` directives.
#[cfg_attr(not(all(unix, not(target_os = "macos"))), allow(dead_code))]
pub fn quote_systemd_arg(arg: &str) -> Result<String> {
    if arg.contains('\n') || arg.contains('\r') || arg.contains('\0') {
        return Err(anyhow!(
            "Systemd path/argument cannot contain newlines or NUL bytes: {arg:?}"
        ));
    }
    let mut out = String::with_capacity(arg.len() + 2);
    out.push('"');
    for ch in arg.chars() {
        match ch {
            '\\' => out.push_str("\\\\"),
            '"' => out.push_str("\\\""),
            '%' => out.push_str("%%"),
            '$' => out.push_str("$$"),
            _ => out.push(ch),
        }
    }
    out.push('"');
    Ok(out)
}

#[cfg_attr(not(target_os = "windows"), allow(dead_code))]
pub fn current_windows_user_id() -> Option<String> {
    let user = std::env::var("USERNAME").ok()?;
    let user = user.trim();
    if user.is_empty() {
        return None;
    }
    if let Ok(domain) = std::env::var("USERDOMAIN") {
        let domain = domain.trim();
        if !domain.is_empty() {
            return Some(format!("{domain}\\{user}"));
        }
    }
    Some(user.to_string())
}

/// Generates a Windows Task Scheduler 1.2 XML definition (strict XSD child order):
/// - Daily CalendarTrigger at `schedule.time` (default 00:01 / 12:01 AM) with same-day hourly
///   catch-up repetition (stops before midnight so custom daytime schedules never fire early)
/// - Optional LogonTrigger with `<UserId>` before `<Delay>` (non-elevated compatible)
/// - `StartWhenAvailable = true`, `RunOnlyIfNetworkAvailable = false` (retries handle offline wake), `IgnoreNew`
/// - `ExecutionTimeLimit` with room for every retry (minimum 10 min)
#[cfg_attr(not(target_os = "windows"), allow(dead_code))]
pub fn build_windows_task_xml(
    cfg: &ScheduleConfig,
    exe_path: &Path,
    base_dir: &Path,
    run_timeout_secs: u64,
    user_id: Option<&str>,
) -> Result<String> {
    cfg.validate()?;
    let (hour, minute) = cfg.parse_hh_mm()?;
    let start_boundary = format!("2026-01-01T{hour:02}:{minute:02}:00");

    // Task Scheduler 1.2 XSD triggerBaseType sequence: Repetition -> StartBoundary -> Enabled.
    // Repeat hourly for the rest of the same calendar day so sleep/wake or Windows' Jan 1 midnight
    // timezone refresh can never cause a whole day to be missed; once sent, `run` skips in ~45ms.
    let remaining_hours = 23u8.saturating_sub(hour);
    let repetition_block = if remaining_hours > 0 {
        format!(
            "      <Repetition>\n        <Interval>PT1H</Interval>\n        <Duration>PT{remaining_hours}H</Duration>\n        <StopAtDurationEnd>false</StopAtDurationEnd>\n      </Repetition>\n"
        )
    } else {
        String::new()
    };

    let log_file = base_dir.join("last-run.log");
    let args = format!(
        "--dir {} run --retry --log-file {}",
        quote_windows_arg(&base_dir.display().to_string()),
        quote_windows_arg(&log_file.display().to_string())
    );

    let user_xml_tag = user_id
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(|u| format!("      <UserId>{}</UserId>\n", xml_escape(u)))
        .unwrap_or_default();

    // Task Scheduler 1.2 XSD logonTriggerType sequence: Enabled -> UserId -> Delay
    let logon_trigger = if cfg.run_on_boot {
        let delay = if cfg.boot_delay_secs > 0 {
            format!("      <Delay>PT{}S</Delay>\n", cfg.boot_delay_secs)
        } else {
            String::new()
        };
        format!(
            "    <LogonTrigger>\n      <Enabled>true</Enabled>\n{user_xml_tag}{delay}    </LogonTrigger>\n"
        )
    } else {
        String::new()
    };

    // Task Scheduler only uses this when the program can't be started at all, not when it exits with
    // an error. Failed runs are retried by `run --retry`.
    let restart_block = if cfg.retry_count > 0 {
        format!(
            "    <RestartOnFailure>\n      <Interval>PT{}M</Interval>\n      <Count>{}</Count>\n    </RestartOnFailure>\n",
            cfg.retry_interval_mins, cfg.retry_count
        )
    } else {
        String::new()
    };

    let retries = u64::from(cfg.retry_count);
    let exec_limit_secs = run_timeout_secs
        .saturating_add(120)
        .saturating_mul(retries + 1)
        .saturating_add(retries * u64::from(cfg.retry_interval_mins) * 60)
        .max(600);
    let wake = if cfg.wake_to_run { "true" } else { "false" };
    let exe_xml = xml_escape(&exe_path.display().to_string());
    let args_xml = xml_escape(&args);
    let cwd_xml = xml_escape(&base_dir.display().to_string());

    Ok(format!(
        r#"<?xml version="1.0" encoding="UTF-16"?>
<Task version="1.2" xmlns="http://schemas.microsoft.com/windows/2004/02/mit/task">
  <RegistrationInfo>
    <Description>Runs TikTokStreak daily (default 00:01) with same-day hourly and boot/logon catch-up.</Description>
  </RegistrationInfo>
  <Triggers>
    <CalendarTrigger>
{repetition_block}      <StartBoundary>{start_boundary}</StartBoundary>
      <Enabled>true</Enabled>
      <ScheduleByDay>
        <DaysInterval>1</DaysInterval>
      </ScheduleByDay>
    </CalendarTrigger>
{logon_trigger}  </Triggers>
  <Principals>
    <Principal id="Author">
{user_xml_tag}      <LogonType>InteractiveToken</LogonType>
      <RunLevel>LeastPrivilege</RunLevel>
    </Principal>
  </Principals>
  <Settings>
    <MultipleInstancesPolicy>IgnoreNew</MultipleInstancesPolicy>
    <DisallowStartIfOnBatteries>false</DisallowStartIfOnBatteries>
    <StopIfGoingOnBatteries>false</StopIfGoingOnBatteries>
    <AllowHardTerminate>true</AllowHardTerminate>
    <StartWhenAvailable>true</StartWhenAvailable>
    <RunOnlyIfNetworkAvailable>false</RunOnlyIfNetworkAvailable>
    <IdleSettings>
      <StopOnIdleEnd>false</StopOnIdleEnd>
      <RestartOnIdle>false</RestartOnIdle>
    </IdleSettings>
    <AllowStartOnDemand>true</AllowStartOnDemand>
    <Enabled>true</Enabled>
    <Hidden>true</Hidden>
    <RunOnlyIfIdle>false</RunOnlyIfIdle>
    <WakeToRun>{wake}</WakeToRun>
    <ExecutionTimeLimit>PT{exec_limit_secs}S</ExecutionTimeLimit>
    <Priority>7</Priority>
{restart_block}  </Settings>
  <Actions Context="Author">
    <Exec>
      <Command>{exe_xml}</Command>
      <Arguments>{args_xml}</Arguments>
      <WorkingDirectory>{cwd_xml}</WorkingDirectory>
    </Exec>
  </Actions>
</Task>
"#
    ))
}

#[cfg_attr(not(target_os = "windows"), allow(dead_code))]
pub fn encode_utf16le_bom(text: &str) -> Vec<u8> {
    let mut bytes = Vec::with_capacity(2 + text.len() * 2);
    bytes.extend_from_slice(&[0xFF, 0xFE]);
    for unit in text.encode_utf16() {
        bytes.extend_from_slice(&unit.to_le_bytes());
    }
    bytes
}

#[cfg_attr(not(target_os = "macos"), allow(dead_code))]
pub fn macos_launchd_label(task_name: &str) -> Result<String> {
    validate_task_name(task_name)?;
    Ok(format!(
        "com.tiktokstreak.{}",
        task_name.to_ascii_lowercase()
    ))
}

/// Generates a macOS LaunchAgent `.plist` with `StartCalendarInterval` (daily at `schedule.time`)
/// and optional `RunAtLoad = true` for first-login catch-up.
/// Note: `RunAtLoad` fires immediately on login/load without `boot_delay_secs`; stdout/stderr go
/// to `/dev/null` because `run --log-file` writes its own rotated `last-run.log`.
#[cfg_attr(not(target_os = "macos"), allow(dead_code))]
pub fn build_macos_launchd_plist(
    cfg: &ScheduleConfig,
    exe_path: &Path,
    base_dir: &Path,
) -> Result<String> {
    cfg.validate()?;
    let (hour, minute) = cfg.parse_hh_mm()?;
    let label = macos_launchd_label(&cfg.task_name)?;
    let log_file = base_dir.join("last-run.log");
    let run_at_load = if cfg.run_on_boot {
        "<true/>"
    } else {
        "<false/>"
    };

    Ok(format!(
        r#"<?xml version="1.0" encoding="UTF-8"?>
<!DOCTYPE plist PUBLIC "-//Apple//DTD PLIST 1.0//EN" "http://www.apple.com/DTDs/PropertyList-1.0.dtd">
<plist version="1.0">
<dict>
  <key>Label</key>
  <string>{label}</string>
  <key>ProgramArguments</key>
  <array>
    <string>{exe}</string>
    <string>--dir</string>
    <string>{dir}</string>
    <string>run</string>
    <string>--retry</string>
    <string>--log-file</string>
    <string>{log}</string>
  </array>
  <key>WorkingDirectory</key>
  <string>{dir}</string>
  <key>StartCalendarInterval</key>
  <dict>
    <key>Hour</key>
    <integer>{hour}</integer>
    <key>Minute</key>
    <integer>{minute}</integer>
  </dict>
  <key>RunAtLoad</key>
  {run_at_load}
  <key>ProcessType</key>
  <string>Background</string>
  <key>StandardOutPath</key>
  <string>/dev/null</string>
  <key>StandardErrorPath</key>
  <string>/dev/null</string>
  <key>EnvironmentVariables</key>
  <dict>
    <key>PATH</key>
    <string>/opt/homebrew/bin:/usr/local/bin:/usr/bin:/bin</string>
  </dict>
</dict>
</plist>
"#,
        label = xml_escape(&label),
        exe = xml_escape(&exe_path.display().to_string()),
        dir = xml_escape(&base_dir.display().to_string()),
        log = xml_escape(&log_file.display().to_string()),
    ))
}

#[cfg_attr(not(all(unix, not(target_os = "macos"))), allow(dead_code))]
pub fn linux_systemd_unit_name(task_name: &str) -> Result<String> {
    validate_task_name(task_name)?;
    Ok(format!("tiktok-streak-{}", task_name.to_ascii_lowercase()))
}

/// Generates a Linux systemd `--user` `.service` unit (`Type=exec` supports `Restart=on-failure`).
#[cfg_attr(not(all(unix, not(target_os = "macos"))), allow(dead_code))]
pub fn build_linux_systemd_service(
    cfg: &ScheduleConfig,
    exe_path: &Path,
    base_dir: &Path,
    run_timeout_secs: u64,
) -> Result<String> {
    cfg.validate()?;
    let log_file = base_dir.join("last-run.log");
    let exe_q = quote_systemd_arg(&exe_path.display().to_string())?;
    let dir_q = quote_systemd_arg(&base_dir.display().to_string())?;
    let dir_raw = escape_systemd_path(&base_dir.display().to_string())?;
    let log_q = quote_systemd_arg(&log_file.display().to_string())?;
    let timeout_secs = run_timeout_secs.saturating_add(120).max(300);

    let (unit_limits, restart_cfg) = if cfg.retry_count > 0 {
        let retry_secs = u64::from(cfg.retry_interval_mins) * 60;
        let burst = u32::from(cfg.retry_count) + 1;
        let interval = retry_secs
            .saturating_add(timeout_secs)
            .saturating_mul(u64::from(cfg.retry_count) + 1)
            .saturating_add(60);
        (
            format!("StartLimitBurst={burst}\nStartLimitIntervalSec={interval}\n"),
            format!("Restart=on-failure\nRestartSec={retry_secs}\n"),
        )
    } else {
        (String::new(), "Restart=no\n".to_string())
    };

    Ok(format!(
        "[Unit]\n\
         Description=TikTokStreak automated streak runner ({task})\n\
         After=network-online.target\n\
         Wants=network-online.target\n\
         {unit_limits}\n\
         [Service]\n\
         Type=exec\n\
         WorkingDirectory={dir_raw}\n\
         ExecStart={exe_q} --dir {dir_q} run --log-file {log_q}\n\
         RuntimeMaxSec={timeout_secs}\n\
         {restart_cfg}",
        task = cfg.task_name
    ))
}

/// Generates a Linux systemd `--user` `.timer` unit with `Persistent=true` catch-up.
#[cfg_attr(not(all(unix, not(target_os = "macos"))), allow(dead_code))]
pub fn build_linux_systemd_timer(cfg: &ScheduleConfig) -> Result<String> {
    cfg.validate()?;
    let (hour, minute) = cfg.parse_hh_mm()?;
    let unit = linux_systemd_unit_name(&cfg.task_name)?;
    let boot_line = if cfg.run_on_boot {
        format!("OnStartupSec={}s\n", cfg.boot_delay_secs.max(1))
    } else {
        String::new()
    };

    Ok(format!(
        "[Unit]\n\
         Description=TikTokStreak daily schedule ({task})\n\n\
         [Timer]\n\
         OnCalendar=*-*-* {hour:02}:{minute:02}:00\n\
         {boot_line}\
         Persistent=true\n\
         AccuracySec=30s\n\
         Unit={unit}.service\n\n\
         [Install]\n\
         WantedBy=timers.target\n",
        task = cfg.task_name
    ))
}

/// Builds a fenced user-crontab snippet for Linux fallback when systemd `--user` is unavailable.
/// Escapes `%` as `\%` per crontab(5) so paths containing `%` are never split into newlines.
#[cfg_attr(not(all(unix, not(target_os = "macos"))), allow(dead_code))]
pub fn build_crontab_block(
    cfg: &ScheduleConfig,
    exe_path: &Path,
    base_dir: &Path,
) -> Result<String> {
    cfg.validate()?;
    let (hour, minute) = cfg.parse_hh_mm()?;
    let log_file = base_dir.join("last-run.log");
    let run_cmd = format!(
        "{} --dir {} run --retry --log-file {}",
        quote_posix_arg(&exe_path.display().to_string())?,
        quote_posix_arg(&base_dir.display().to_string())?,
        quote_posix_arg(&log_file.display().to_string())?,
    )
    .replace('%', "\\%");

    let begin = format!("# BEGIN tiktok-streak:{}", cfg.task_name);
    let end = format!("# END tiktok-streak:{}", cfg.task_name);
    let mut lines = vec![begin, format!("{minute} {hour} * * * {run_cmd}")];
    if cfg.run_on_boot {
        if cfg.boot_delay_secs > 0 {
            lines.push(format!(
                "@reboot sleep {} && {run_cmd}",
                cfg.boot_delay_secs
            ));
        } else {
            lines.push(format!("@reboot {run_cmd}"));
        }
    }
    lines.push(end);
    Ok(lines.join("\n"))
}

#[cfg_attr(not(all(unix, not(target_os = "macos"))), allow(dead_code))]
pub fn remove_crontab_block(existing: &str, task_name: &str) -> Result<(String, bool)> {
    validate_task_name(task_name)?;
    let begin = format!("# BEGIN tiktok-streak:{task_name}");
    let end = format!("# END tiktok-streak:{task_name}");
    let mut out = Vec::new();
    let mut inside = false;
    let mut removed = false;
    for line in existing.lines() {
        if line.trim() == begin {
            if inside {
                return Err(anyhow!(
                    "Malformed crontab: nested `{begin}` marker without matching `{end}`"
                ));
            }
            inside = true;
            removed = true;
            continue;
        }
        if inside {
            if line.trim() == end {
                inside = false;
            }
            continue;
        }
        out.push(line);
    }
    if inside {
        return Err(anyhow!(
            "Malformed crontab: `{begin}` is missing its closing `{end}` marker; refusing to truncate remaining cron entries"
        ));
    }
    let mut joined = out.join("\n");
    if !joined.is_empty() && !joined.ends_with('\n') {
        joined.push('\n');
    }
    Ok((joined, removed))
}

#[cfg_attr(not(all(unix, not(target_os = "macos"))), allow(dead_code))]
pub fn upsert_crontab_block(
    existing: &str,
    cfg: &ScheduleConfig,
    exe_path: &Path,
    base_dir: &Path,
) -> Result<String> {
    let (cleaned, _) = remove_crontab_block(existing, &cfg.task_name)?;
    let block = build_crontab_block(cfg, exe_path, base_dir)?;
    let mut out = cleaned;
    if !out.is_empty() && !out.ends_with('\n') {
        out.push('\n');
    }
    out.push_str(&block);
    out.push('\n');
    Ok(out)
}

/// Matches a macOS `XPC_SERVICE_NAME` against the exact LaunchAgent label for `task_name`.
pub fn macos_service_matches(service_name: &str, task_name: &str) -> bool {
    macos_launchd_label(task_name)
        .map(|label| service_name == label)
        .unwrap_or(false)
}

/// True inside a run that launchd started for `task_name`. Reloading or unloading that agent from
/// inside its own run terminates this process. The other schedulers let a task replace itself.
pub fn running_as_scheduled_task_for(task_name: &str) -> bool {
    cfg!(target_os = "macos")
        && std::env::var("XPC_SERVICE_NAME").is_ok_and(|n| macos_service_matches(&n, task_name))
}

// ───────────────────────────── Windows implementation ─────────────────────────────

#[cfg(target_os = "windows")]
fn is_not_found_output(stderr: &str, stdout: &str) -> bool {
    let combined = format!("{stdout} {stderr}").to_lowercase();
    combined.contains("cannot find the file specified")
        || combined.contains("cannot find the path specified")
        || combined.contains("does not exist")
        || combined.contains("0x80070002")
}

/// The console-less launcher next to `exe_path`, if it is there. A task that starts the console
/// binary directly pops up a visible window on every run (Task Scheduler's `Hidden` doesn't prevent
/// that), so scheduled runs go through `tiktok-streakw.exe` instead.
#[cfg_attr(not(target_os = "windows"), allow(dead_code))]
pub fn background_launcher(exe_path: &Path) -> std::path::PathBuf {
    let launcher = exe_path.with_file_name(if cfg!(windows) {
        "tiktok-streakw.exe"
    } else {
        "tiktok-streakw"
    });
    if launcher.is_file() {
        launcher
    } else {
        exe_path.to_path_buf()
    }
}

#[cfg(target_os = "windows")]
pub fn install_task(
    cfg: &ScheduleConfig,
    exe_path: &Path,
    base_dir: &Path,
    run_timeout_secs: u64,
) -> Result<()> {
    let user_id = current_windows_user_id();
    let xml = build_windows_task_xml(
        cfg,
        &background_launcher(exe_path),
        base_dir,
        run_timeout_secs,
        user_id.as_deref(),
    )?;
    let tmp_xml = std::env::temp_dir().join(format!(
        "tiktok-streak-task-{}-{}.xml",
        cfg.task_name,
        std::process::id()
    ));
    std::fs::write(&tmp_xml, encode_utf16le_bom(&xml))
        .with_context(|| format!("Failed to write temp task XML {}", tmp_xml.display()))?;

    let output = Command::new("schtasks.exe")
        .args(["/Create", "/F", "/TN", &cfg.task_name, "/XML"])
        .arg(&tmp_xml)
        .output();

    let _ = std::fs::remove_file(&tmp_xml);

    let output = output.context("Failed to execute schtasks.exe")?;
    if !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr);
        let stdout = String::from_utf8_lossy(&output.stdout);
        return Err(anyhow!(
            "schtasks /Create failed ({}): {} {}",
            output.status,
            stdout.trim(),
            stderr.trim()
        ));
    }
    Ok(())
}

#[cfg(target_os = "windows")]
fn windows_task_not_found(task_name: &str, stderr: &str, stdout: &str) -> bool {
    if is_not_found_output(stderr, stdout) {
        return true;
    }
    // Locale-independent fallback for non-English Windows where schtasks.exe localizes its errors.
    // `task_name` is already validated to `[A-Za-z0-9_-]+`.
    if validate_task_name(task_name).is_err() {
        return false;
    }
    let ps_cmd = format!(
        "if (Get-ScheduledTask -TaskName '{task_name}' -ErrorAction SilentlyContinue) {{ exit 0 }} else {{ exit 2 }}"
    );
    Command::new("powershell.exe")
        .args(["-NoProfile", "-NonInteractive", "-Command", &ps_cmd])
        .output()
        .map(|o| o.status.code() == Some(2))
        .unwrap_or(false)
}

#[cfg(target_os = "windows")]
pub fn remove_task_by_name(task_name: &str) -> Result<bool> {
    // Defense in depth: reject wildcards (`*`), path traversal (`\`), or spaces before calling schtasks.
    validate_task_name(task_name)?;
    let output = Command::new("schtasks.exe")
        .args(["/Delete", "/F", "/TN", task_name])
        .output()
        .context("Failed to execute schtasks.exe")?;
    if output.status.success() {
        return Ok(true);
    }
    let stderr = String::from_utf8_lossy(&output.stderr);
    let stdout = String::from_utf8_lossy(&output.stdout);
    if windows_task_not_found(task_name, &stderr, &stdout) {
        return Ok(false);
    }
    Err(anyhow!(
        "schtasks /Delete failed ({}): {} {}",
        output.status,
        stdout.trim(),
        stderr.trim()
    ))
}

#[cfg(target_os = "windows")]
pub fn remove_task(cfg: &ScheduleConfig) -> Result<bool> {
    cfg.validate()?;
    remove_task_by_name(&cfg.task_name)
}

#[cfg(target_os = "windows")]
pub fn task_exists(cfg: &ScheduleConfig) -> Result<bool> {
    cfg.validate()?;
    let output = Command::new("schtasks.exe")
        .args(["/Query", "/TN", &cfg.task_name])
        .output()
        .context("Failed to execute schtasks.exe")?;
    if output.status.success() {
        return Ok(true);
    }
    let stderr = String::from_utf8_lossy(&output.stderr);
    let stdout = String::from_utf8_lossy(&output.stdout);
    if windows_task_not_found(&cfg.task_name, &stderr, &stdout) {
        return Ok(false);
    }
    Err(anyhow!(
        "schtasks /Query failed ({}): {} {}",
        output.status,
        stdout.trim(),
        stderr.trim()
    ))
}

#[cfg(target_os = "windows")]
pub fn query_task_summary(cfg: &ScheduleConfig) -> Result<Option<String>> {
    cfg.validate()?;
    let output = Command::new("schtasks.exe")
        .args(["/Query", "/TN", &cfg.task_name, "/FO", "LIST"])
        .output()
        .context("Failed to execute schtasks.exe")?;
    if output.status.success() {
        return Ok(Some(
            String::from_utf8_lossy(&output.stdout).trim().to_string(),
        ));
    }
    let stderr = String::from_utf8_lossy(&output.stderr);
    let stdout = String::from_utf8_lossy(&output.stdout);
    if windows_task_not_found(&cfg.task_name, &stderr, &stdout) {
        return Ok(None);
    }
    Err(anyhow!(
        "schtasks /Query failed ({}): {} {}",
        output.status,
        stdout.trim(),
        stderr.trim()
    ))
}

// ───────────────────────────── macOS implementation ─────────────────────────────

#[cfg(target_os = "macos")]
fn macos_plist_path(task_name: &str) -> Result<std::path::PathBuf> {
    let label = macos_launchd_label(task_name)?;
    let home = std::env::var_os("HOME")
        .filter(|h| !h.is_empty())
        .ok_or_else(|| anyhow!("HOME is not set"))?;
    Ok(std::path::PathBuf::from(home)
        .join("Library")
        .join("LaunchAgents")
        .join(format!("{label}.plist")))
}

#[cfg(target_os = "macos")]
fn macos_gui_domain() -> String {
    unsafe extern "C" {
        fn getuid() -> u32;
    }
    format!("gui/{}", unsafe { getuid() })
}

#[cfg(target_os = "macos")]
fn unload_macos_agent(domain: &str, label: &str, plist_path: &Path) {
    let booted_label = Command::new("launchctl")
        .args(["bootout", &format!("{domain}/{label}")])
        .output()
        .map(|o| o.status.success())
        .unwrap_or(false);
    let booted_plist = if !booted_label && plist_path.exists() {
        Command::new("launchctl")
            .args(["bootout", domain])
            .arg(plist_path)
            .output()
            .map(|o| o.status.success())
            .unwrap_or(false)
    } else {
        false
    };
    // Only fall back to legacy `unload` when bootout did not unload it, and never pass `-w`
    // (which persists a disabled override in launchd's DB that blocks future `bootstrap` calls).
    if !booted_label && !booted_plist && plist_path.exists() {
        let _ = Command::new("launchctl")
            .arg("unload")
            .arg(plist_path)
            .output();
    }
}

#[cfg(target_os = "macos")]
pub fn install_task(
    cfg: &ScheduleConfig,
    exe_path: &Path,
    base_dir: &Path,
    _run_timeout_secs: u64,
) -> Result<()> {
    let plist_path = macos_plist_path(&cfg.task_name)?;
    let label = macos_launchd_label(&cfg.task_name)?;
    let existed_before = plist_path.exists();
    if let Some(parent) = plist_path.parent() {
        std::fs::create_dir_all(parent)
            .with_context(|| format!("Failed creating {}", parent.display()))?;
    }
    let content = build_macos_launchd_plist(cfg, exe_path, base_dir)?;
    let tmp = plist_path.with_extension(format!("plist.tmp.{}", std::process::id()));
    std::fs::write(&tmp, content).with_context(|| format!("Failed writing {}", tmp.display()))?;
    std::fs::rename(&tmp, &plist_path).with_context(|| {
        let _ = std::fs::remove_file(&tmp);
        format!("Failed replacing {}", plist_path.display())
    })?;

    let domain = macos_gui_domain();
    unload_macos_agent(&domain, &label, &plist_path);
    // Clear any stale disabled override before bootstrapping the LaunchAgent
    let _ = Command::new("launchctl")
        .args(["enable", &format!("{domain}/{label}")])
        .output();

    let out = Command::new("launchctl")
        .args(["bootstrap", &domain])
        .arg(&plist_path)
        .output()
        .context("Failed to execute launchctl")?;
    if !out.status.success() {
        // Fallback for older macOS / headless SSH sessions without GUI bootstrap domain
        let legacy = Command::new("launchctl")
            .args(["load", "-w"])
            .arg(&plist_path)
            .output()
            .context("Failed to execute launchctl load")?;
        if !legacy.status.success() {
            if !existed_before {
                let _ = std::fs::remove_file(&plist_path);
            }
            let stderr = String::from_utf8_lossy(&out.stderr);
            let leg_err = String::from_utf8_lossy(&legacy.stderr);
            return Err(anyhow!(
                "launchctl bootstrap failed: {} (fallback load: {})",
                stderr.trim(),
                leg_err.trim()
            ));
        }
    }
    Ok(())
}

#[cfg(target_os = "macos")]
pub fn remove_task_by_name(task_name: &str) -> Result<bool> {
    let plist_path = macos_plist_path(task_name)?;
    let label = macos_launchd_label(task_name)?;
    let existed = plist_path.exists();
    let domain = macos_gui_domain();
    // From inside this agent's own run, `bootout` terminates this process, so remove the plist first
    let from_own_run = running_as_scheduled_task_for(task_name);
    if !from_own_run {
        unload_macos_agent(&domain, &label, &plist_path);
    }
    if existed {
        std::fs::remove_file(&plist_path)
            .with_context(|| format!("Failed removing {}", plist_path.display()))?;
    }
    if from_own_run {
        unload_macos_agent(&domain, &label, &plist_path);
    }
    Ok(existed)
}

#[cfg(target_os = "macos")]
pub fn remove_task(cfg: &ScheduleConfig) -> Result<bool> {
    cfg.validate()?;
    remove_task_by_name(&cfg.task_name)
}

#[cfg(target_os = "macos")]
pub fn task_exists(cfg: &ScheduleConfig) -> Result<bool> {
    cfg.validate()?;
    Ok(macos_plist_path(&cfg.task_name)?.exists())
}

#[cfg(target_os = "macos")]
pub fn query_task_summary(cfg: &ScheduleConfig) -> Result<Option<String>> {
    cfg.validate()?;
    let plist_path = macos_plist_path(&cfg.task_name)?;
    if !plist_path.exists() {
        return Ok(None);
    }
    let label = macos_launchd_label(&cfg.task_name)?;
    let domain = macos_gui_domain();
    let loaded = Command::new("launchctl")
        .args(["print", &format!("{domain}/{label}")])
        .output()
        .map(|o| o.status.success())
        .unwrap_or(false);
    Ok(Some(format!(
        "Scheduler : macOS launchd\nLabel     : {label}\nPlist     : {}\nState     : {}\nDaily at  : {} (run_on_boot={})",
        plist_path.display(),
        if loaded {
            "loaded"
        } else {
            "installed (loads on next login)"
        },
        cfg.time,
        cfg.run_on_boot
    )))
}

// ───────────────────────────── Linux / Unix implementation ─────────────────────────────

#[cfg(all(unix, not(target_os = "macos")))]
fn systemd_user_dir() -> Result<std::path::PathBuf> {
    if let Some(xdg) = std::env::var_os("XDG_CONFIG_HOME")
        && !xdg.is_empty()
    {
        return Ok(std::path::PathBuf::from(xdg).join("systemd").join("user"));
    }
    let home = std::env::var_os("HOME")
        .filter(|h| !h.is_empty())
        .ok_or_else(|| anyhow!("HOME is not set"))?;
    Ok(std::path::PathBuf::from(home)
        .join(".config")
        .join("systemd")
        .join("user"))
}

#[cfg(all(unix, not(target_os = "macos")))]
fn systemd_user_available() -> bool {
    Command::new("systemctl")
        .args(["--user", "show-environment"])
        .output()
        .map(|o| o.status.success())
        .unwrap_or(false)
}

#[cfg(all(unix, not(target_os = "macos")))]
fn read_user_crontab() -> Result<String> {
    let out = Command::new("crontab")
        .env("LC_ALL", "C")
        .arg("-l")
        .output()
        .context("Failed to execute crontab (for containers without cron/systemd, use `tiktok-streak daemon`)")?;
    if out.status.success() {
        return Ok(String::from_utf8_lossy(&out.stdout).to_string());
    }
    let stderr = String::from_utf8_lossy(&out.stderr).to_lowercase();
    if stderr.contains("no crontab") {
        return Ok(String::new());
    }
    Err(anyhow!("crontab -l failed: {}", stderr.trim()))
}

#[cfg(all(unix, not(target_os = "macos")))]
fn write_atomic_unit(path: &Path, content: &str) -> Result<()> {
    let tmp = path.with_extension(format!("tmp.{}", std::process::id()));
    std::fs::write(&tmp, content).with_context(|| format!("Failed writing {}", tmp.display()))?;
    std::fs::rename(&tmp, path).with_context(|| {
        let _ = std::fs::remove_file(&tmp);
        format!("Failed replacing {}", path.display())
    })?;
    Ok(())
}

#[cfg(all(unix, not(target_os = "macos")))]
fn write_user_crontab(contents: &str) -> Result<()> {
    use std::io::Write;
    use std::process::Stdio;
    let mut child = Command::new("crontab")
        .arg("-")
        .stdin(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .context("Failed to execute crontab -")?;
    let write_res = if let Some(mut stdin) = child.stdin.take() {
        stdin.write_all(contents.as_bytes())
    } else {
        Ok(())
    };
    let out = child.wait_with_output()?;
    if !out.status.success() {
        return Err(anyhow!(
            "crontab install failed: {}",
            String::from_utf8_lossy(&out.stderr).trim()
        ));
    }
    write_res?;
    Ok(())
}

#[cfg(all(unix, not(target_os = "macos")))]
pub fn install_task(
    cfg: &ScheduleConfig,
    exe_path: &Path,
    base_dir: &Path,
    run_timeout_secs: u64,
) -> Result<()> {
    cfg.validate()?;
    if systemd_user_available() {
        let dir = systemd_user_dir()?;
        std::fs::create_dir_all(&dir)
            .with_context(|| format!("Failed creating {}", dir.display()))?;
        let unit = linux_systemd_unit_name(&cfg.task_name)?;
        let service_path = dir.join(format!("{unit}.service"));
        let timer_path = dir.join(format!("{unit}.timer"));
        let svc_existed = service_path.exists();
        let tmr_existed = timer_path.exists();

        let service_body = build_linux_systemd_service(cfg, exe_path, base_dir, run_timeout_secs)?;
        let timer_body = build_linux_systemd_timer(cfg)?;
        write_atomic_unit(&service_path, &service_body)?;
        if let Err(err) = write_atomic_unit(&timer_path, &timer_body) {
            if !svc_existed {
                let _ = std::fs::remove_file(&service_path);
            }
            return Err(err);
        }

        let rollback = || {
            if !svc_existed {
                let _ = std::fs::remove_file(&service_path);
            }
            if !tmr_existed {
                let _ = std::fs::remove_file(&timer_path);
            }
        };

        let reload = Command::new("systemctl")
            .args(["--user", "daemon-reload"])
            .output()
            .context("Failed running systemctl --user daemon-reload");
        match reload {
            Ok(o) if o.status.success() => {}
            Ok(o) => {
                rollback();
                return Err(anyhow!(
                    "systemctl --user daemon-reload failed: {}",
                    String::from_utf8_lossy(&o.stderr).trim()
                ));
            }
            Err(err) => {
                rollback();
                return Err(err);
            }
        }

        let enable = Command::new("systemctl")
            .args(["--user", "enable", "--now", &format!("{unit}.timer")])
            .output()
            .context("Failed enabling systemd user timer");
        match enable {
            Ok(o) if o.status.success() => {}
            Ok(o) => {
                rollback();
                return Err(anyhow!(
                    "systemctl --user enable --now {unit}.timer failed: {}",
                    String::from_utf8_lossy(&o.stderr).trim()
                ));
            }
            Err(err) => {
                rollback();
                return Err(err);
            }
        }
        // Clean up any stale crontab fallback block for the same task
        if let Ok(existing) = read_user_crontab()
            && let Ok((cleaned, true)) = remove_crontab_block(&existing, &cfg.task_name)
        {
            let _ = write_user_crontab(&cleaned);
        }
        return Ok(());
    }

    // Fallback: user crontab (also remove any stale systemd user units for the same task)
    let existing = read_user_crontab()?;
    let updated = upsert_crontab_block(&existing, cfg, exe_path, base_dir)?;
    write_user_crontab(&updated)?;
    if let Ok(unit) = linux_systemd_unit_name(&cfg.task_name)
        && let Ok(dir) = systemd_user_dir()
    {
        for ext in ["timer", "service"] {
            let _ = std::fs::remove_file(dir.join(format!("{unit}.{ext}")));
        }
    }
    Ok(())
}

#[cfg(all(unix, not(target_os = "macos")))]
pub fn remove_task_by_name(task_name: &str) -> Result<bool> {
    validate_task_name(task_name)?;
    let mut removed_any = false;
    let unit = linux_systemd_unit_name(task_name)?;

    if systemd_user_available() {
        let _ = Command::new("systemctl")
            .args(["--user", "disable", "--now", &format!("{unit}.timer")])
            .output();
    }
    if let Ok(dir) = systemd_user_dir() {
        for ext in ["timer", "service"] {
            let p = dir.join(format!("{unit}.{ext}"));
            if p.exists() {
                std::fs::remove_file(&p)
                    .with_context(|| format!("Failed removing {}", p.display()))?;
                removed_any = true;
            }
        }
        if removed_any && systemd_user_available() {
            let _ = Command::new("systemctl")
                .args(["--user", "daemon-reload"])
                .output();
        }
    }

    if let Ok(existing) = read_user_crontab() {
        let (cleaned, had_cron) = remove_crontab_block(&existing, task_name)?;
        if had_cron {
            write_user_crontab(&cleaned)?;
            removed_any = true;
        }
    }

    Ok(removed_any)
}

#[cfg(all(unix, not(target_os = "macos")))]
pub fn remove_task(cfg: &ScheduleConfig) -> Result<bool> {
    cfg.validate()?;
    remove_task_by_name(&cfg.task_name)
}

#[cfg(all(unix, not(target_os = "macos")))]
pub fn task_exists(cfg: &ScheduleConfig) -> Result<bool> {
    cfg.validate()?;
    let unit = linux_systemd_unit_name(&cfg.task_name)?;
    if let Ok(dir) = systemd_user_dir()
        && dir.join(format!("{unit}.timer")).exists()
    {
        return Ok(true);
    }
    if let Ok(existing) = read_user_crontab() {
        let marker = format!("# BEGIN tiktok-streak:{}", cfg.task_name);
        if existing.lines().any(|l| l.trim() == marker) {
            return Ok(true);
        }
    }
    Ok(false)
}

#[cfg(all(unix, not(target_os = "macos")))]
pub fn query_task_summary(cfg: &ScheduleConfig) -> Result<Option<String>> {
    cfg.validate()?;
    let unit = linux_systemd_unit_name(&cfg.task_name)?;
    if let Ok(dir) = systemd_user_dir() {
        let timer_path = dir.join(format!("{unit}.timer"));
        if timer_path.exists() {
            let state = if systemd_user_available() {
                Command::new("systemctl")
                    .args(["--user", "is-active", &format!("{unit}.timer")])
                    .output()
                    .map(|o| String::from_utf8_lossy(&o.stdout).trim().to_string())
                    .unwrap_or_else(|_| "unknown".to_string())
            } else {
                "installed (systemd --user inactive)".to_string()
            };
            return Ok(Some(format!(
                "Scheduler : Linux systemd --user\nUnit      : {unit}.timer\nPath      : {}\nState     : {state}\nDaily at  : {} (Persistent=true, run_on_boot={})",
                timer_path.display(),
                cfg.time,
                cfg.run_on_boot
            )));
        }
    }
    if let Ok(existing) = read_user_crontab() {
        let marker = format!("# BEGIN tiktok-streak:{}", cfg.task_name);
        if existing.lines().any(|l| l.trim() == marker) {
            return Ok(Some(format!(
                "Scheduler : Linux crontab\nTask      : {}\nDaily at  : {} (run_on_boot={})",
                cfg.task_name, cfg.time, cfg.run_on_boot
            )));
        }
    }
    Ok(None)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::PathBuf;

    #[test]
    fn builds_valid_midnight_and_boot_task_xml_with_xsd_element_order() {
        let cfg = ScheduleConfig::default();
        let xml = build_windows_task_xml(
            &cfg,
            &PathBuf::from(r"C:\Repository\tiktok-streak\target\release\tiktok-streak.exe"),
            &PathBuf::from(r"C:\Repository\tiktok-streak"),
            900,
            Some(r"PC\alice"),
        )
        .unwrap();

        assert!(xml.contains("<StartBoundary>2026-01-01T00:01:00</StartBoundary>"));
        let rep_pos = xml.find("<Repetition>").unwrap();
        let sb_pos = xml.find("<StartBoundary>").unwrap();
        assert!(
            rep_pos < sb_pos,
            "<Repetition> must precede <StartBoundary> per XSD"
        );
        assert!(xml.contains("<Interval>PT1H</Interval>"));
        assert!(xml.contains("<Duration>PT23H</Duration>"));
        assert!(xml.contains("<RunOnlyIfNetworkAvailable>false</RunOnlyIfNetworkAvailable>"));
        assert!(xml.contains("<ExecutionTimeLimit>PT4440S</ExecutionTimeLimit>"));
        let uid_pos = xml.find("<UserId>PC\\alice</UserId>").unwrap();
        let delay_pos = xml.find("<Delay>PT45S</Delay>").unwrap();
        assert!(uid_pos < delay_pos, "<UserId> must precede <Delay> per XSD");
        assert!(xml.contains("<RestartOnFailure>"));
        assert!(xml.contains("tiktok-streak&quot; run --retry --log-file"));

        // Daytime schedule bounds hourly repetition to the same calendar day (never crosses midnight)
        let daytime = ScheduleConfig {
            time: "09:30".into(),
            ..Default::default()
        };
        let daytime_xml = build_windows_task_xml(
            &daytime,
            &PathBuf::from(r"C:\app\tiktok-streak.exe"),
            &PathBuf::from(r"C:\app"),
            180,
            None,
        )
        .unwrap();
        assert!(daytime_xml.contains("<Duration>PT14H</Duration>"));

        let late = ScheduleConfig {
            time: "23:30".into(),
            ..Default::default()
        };
        let late_xml = build_windows_task_xml(
            &late,
            &PathBuf::from(r"C:\app\tiktok-streak.exe"),
            &PathBuf::from(r"C:\app"),
            180,
            None,
        )
        .unwrap();
        assert!(!late_xml.contains("<Repetition>"));
    }

    #[test]
    fn scheduled_runs_use_the_window_less_launcher_when_it_exists() {
        let dir = std::env::temp_dir().join(format!("ts_launcher_{}", std::process::id()));
        let _ = std::fs::create_dir_all(&dir);
        let (main_name, launcher_name) = if cfg!(windows) {
            ("tiktok-streak.exe", "tiktok-streakw.exe")
        } else {
            ("tiktok-streak", "tiktok-streakw")
        };
        let exe = dir.join(main_name);
        std::fs::write(&exe, "").unwrap();
        // Without the launcher the console binary is used as is
        assert_eq!(background_launcher(&exe), exe);
        let launcher = dir.join(launcher_name);
        std::fs::write(&launcher, "").unwrap();
        assert_eq!(background_launcher(&exe), launcher);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn handles_zero_boot_delay_zero_retries_and_missing_userid() {
        let cfg = ScheduleConfig {
            boot_delay_secs: 0,
            retry_count: 0,
            ..Default::default()
        };
        let xml = build_windows_task_xml(
            &cfg,
            &PathBuf::from(r"C:\app\tiktok-streak.exe"),
            &PathBuf::from(r"C:\app"),
            180,
            None,
        )
        .unwrap();

        assert!(!xml.contains("<Delay>"));
        assert!(!xml.contains("<RestartOnFailure>"));
        assert!(!xml.contains("<UserId>"));
        assert!(xml.contains("<ExecutionTimeLimit>PT600S</ExecutionTimeLimit>"));
    }

    #[test]
    fn builds_valid_macos_launchd_plist() {
        let cfg = ScheduleConfig {
            time: "09:15".into(),
            run_on_boot: true,
            ..Default::default()
        };
        let plist = build_macos_launchd_plist(
            &cfg,
            &PathBuf::from("/usr/local/bin/tiktok-streak"),
            &PathBuf::from("/Users/alice/tiktok & friends"),
        )
        .unwrap();

        assert!(plist.contains("<string>com.tiktokstreak.tiktokstreak</string>"));
        assert!(plist.contains("<integer>9</integer>"));
        assert!(plist.contains("<integer>15</integer>"));
        assert!(plist.contains("<true/>"));
        assert!(plist.contains("<string>--retry</string>"));
        assert!(plist.contains("tiktok &amp; friends"));
    }

    #[test]
    fn builds_valid_linux_systemd_service_and_timer() {
        let cfg = ScheduleConfig {
            time: "00:05".into(),
            run_on_boot: true,
            boot_delay_secs: 45,
            retry_count: 3,
            retry_interval_mins: 2,
            ..Default::default()
        };
        let svc = build_linux_systemd_service(
            &cfg,
            &PathBuf::from("/opt/tiktok-streak/tiktok-streak"),
            &PathBuf::from("/home/alice/my dir 100%"),
            180,
        )
        .unwrap();
        let timer = build_linux_systemd_timer(&cfg).unwrap();

        assert!(svc.contains("Type=exec"));
        assert!(!svc.contains("Type=oneshot"));
        assert!(svc.contains("WorkingDirectory=/home/alice/my dir 100%%\n"));
        assert!(svc.contains("RuntimeMaxSec=300"));
        assert!(svc.contains("Restart=on-failure"));
        // systemd does the retrying itself
        assert!(!svc.contains("--retry"));
        assert!(svc.contains("RestartSec=120"));
        assert!(svc.contains("StartLimitBurst=4"));
        assert!(timer.contains("OnCalendar=*-*-* 00:05:00"));
        assert!(timer.contains("OnStartupSec=45s"));
        assert!(timer.contains("Persistent=true"));
    }

    #[test]
    fn upserts_and_removes_linux_crontab_block_cleanly() {
        let cfg = ScheduleConfig {
            time: "06:30".into(),
            run_on_boot: true,
            boot_delay_secs: 30,
            ..Default::default()
        };
        let existing = "0 1 * * * /usr/bin/backup\n";
        let updated = upsert_crontab_block(
            existing,
            &cfg,
            &PathBuf::from("/usr/local/bin/tiktok-streak"),
            &PathBuf::from("/home/o'brien/100% streak"),
        )
        .unwrap();

        assert!(updated.contains("0 1 * * * /usr/bin/backup"));
        assert!(updated.contains("# BEGIN tiktok-streak:TikTokStreak"));
        assert!(updated.contains("30 6 * * * '/usr/local/bin/tiktok-streak'"));
        assert_eq!(updated.matches(" run --retry --log-file ").count(), 2);
        assert!(updated.contains("'/home/o'\\''brien/100\\% streak'"));
        assert!(updated.contains("@reboot sleep 30 && "));

        // Upserting again replaces instead of duplicating
        let updated2 = upsert_crontab_block(
            &updated,
            &cfg,
            &PathBuf::from("/usr/local/bin/tiktok-streak"),
            &PathBuf::from("/home/o'brien/100% streak"),
        )
        .unwrap();
        assert_eq!(
            updated2
                .matches("# BEGIN tiktok-streak:TikTokStreak")
                .count(),
            1
        );

        let (removed_text, was_removed) = remove_crontab_block(&updated2, "TikTokStreak").unwrap();
        assert!(was_removed);
        assert_eq!(removed_text, "0 1 * * * /usr/bin/backup\n");

        // Unclosed fence refuses to wipe subsequent cron entries
        let broken = "# BEGIN tiktok-streak:TikTokStreak\n0 0 * * * foo\n0 2 * * * keep\n";
        assert!(remove_crontab_block(broken, "TikTokStreak").is_err());
    }

    #[test]
    fn remove_task_by_name_rejects_wildcards_and_paths() {
        assert!(remove_task_by_name("*").is_err());
        assert!(remove_task_by_name(r"\Microsoft\Windows\Foo").is_err());
        assert!(remove_task_by_name("bad name").is_err());
    }

    #[test]
    fn quotes_windows_posix_and_systemd_args_safely() {
        assert_eq!(quote_windows_arg(r"C:\"), r#""C:\\""#);
        assert_eq!(quote_windows_arg(r"C:\my dir\"), r#""C:\my dir\\""#);
        assert_eq!(quote_windows_arg(r#"a"b"#), r#""a\"b""#);
        assert_eq!(quote_posix_arg("a'b").unwrap(), "'a'\\''b'");
        assert!(quote_posix_arg("bad\nline").is_err());
        assert_eq!(
            quote_systemd_arg(r#"a\b"c%d$e"#).unwrap(),
            r#""a\\b\"c%%d$$e""#
        );
        assert!(quote_systemd_arg("bad\nline").is_err());
        assert_eq!(
            escape_systemd_path("/home/100% dir").unwrap(),
            "/home/100%% dir"
        );
        assert!(escape_systemd_path("relative/path").is_err());
        assert!(escape_systemd_path("/trailing/backslash\\").is_err());
        assert!(escape_systemd_path("/trailing/space ").is_err());
        assert!(macos_service_matches(
            "com.tiktokstreak.tiktokstreak",
            "TikTokStreak"
        ));
        assert!(!macos_service_matches(
            "com.tiktokstreak.other",
            "TikTokStreak"
        ));
    }

    #[test]
    fn encodes_utf16le_with_bom() {
        let bytes = encode_utf16le_bom("A");
        assert_eq!(bytes, vec![0xFF, 0xFE, b'A', 0x00]);
    }
}
