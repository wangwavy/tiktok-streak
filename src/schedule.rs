use crate::config::{ScheduleConfig, validate_task_name};
use anyhow::{Context, Result, anyhow};
use std::path::Path;

#[cfg(target_os = "windows")]
use std::process::Command;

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
/// - Daily CalendarTrigger at `schedule.time` (default 00:00 / 12:00 AM)
/// - Optional LogonTrigger with `<UserId>` before `<Delay>` (non-elevated compatible)
/// - `StartWhenAvailable = true`, `RunOnlyIfNetworkAvailable = true`, `IgnoreNew`
/// - `ExecutionTimeLimit` sized >= `run_timeout_secs + 120s` (minimum 10 min)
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

    let log_file = base_dir.join("last-run.log");
    let args = format!(
        "--dir {} run --log-file {}",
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

    let restart_block = if cfg.retry_count > 0 {
        format!(
            "    <RestartOnFailure>\n      <Interval>PT{}M</Interval>\n      <Count>{}</Count>\n    </RestartOnFailure>\n",
            cfg.retry_interval_mins, cfg.retry_count
        )
    } else {
        String::new()
    };

    let exec_limit_secs = run_timeout_secs.saturating_add(120).max(600);
    let wake = if cfg.wake_to_run { "true" } else { "false" };
    let exe_xml = xml_escape(&exe_path.display().to_string());
    let args_xml = xml_escape(&args);
    let cwd_xml = xml_escape(&base_dir.display().to_string());

    Ok(format!(
        r#"<?xml version="1.0" encoding="UTF-16"?>
<Task version="1.2" xmlns="http://schemas.microsoft.com/windows/2004/02/mit/task">
  <RegistrationInfo>
    <Description>Runs TikTokStreak daily (default 00:00) and on first boot/logon if missed.</Description>
  </RegistrationInfo>
  <Triggers>
    <CalendarTrigger>
      <StartBoundary>{start_boundary}</StartBoundary>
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
    <RunOnlyIfNetworkAvailable>true</RunOnlyIfNetworkAvailable>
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

pub fn encode_utf16le_bom(text: &str) -> Vec<u8> {
    let mut bytes = Vec::with_capacity(2 + text.len() * 2);
    bytes.extend_from_slice(&[0xFF, 0xFE]);
    for unit in text.encode_utf16() {
        bytes.extend_from_slice(&unit.to_le_bytes());
    }
    bytes
}

#[cfg(target_os = "windows")]
fn is_not_found_output(stderr: &str, stdout: &str) -> bool {
    let combined = format!("{stdout} {stderr}").to_lowercase();
    combined.contains("cannot find the file specified")
        || combined.contains("cannot find the path specified")
        || combined.contains("does not exist")
        || combined.contains("0x80070002")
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
        exe_path,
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
    if is_not_found_output(&stderr, &stdout) {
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
    if is_not_found_output(&stderr, &stdout) {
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
    if is_not_found_output(&stderr, &stdout) {
        return Ok(None);
    }
    Err(anyhow!(
        "schtasks /Query failed ({}): {} {}",
        output.status,
        stdout.trim(),
        stderr.trim()
    ))
}

#[cfg(not(target_os = "windows"))]
pub fn install_task(
    _cfg: &ScheduleConfig,
    _exe_path: &Path,
    _base_dir: &Path,
    _run_timeout_secs: u64,
) -> Result<()> {
    Err(anyhow!(
        "Automatic OS scheduling is currently implemented for Windows Task Scheduler; on Unix add a cron entry."
    ))
}

#[cfg(not(target_os = "windows"))]
pub fn remove_task_by_name(task_name: &str) -> Result<bool> {
    validate_task_name(task_name)?;
    Ok(false)
}

#[cfg(not(target_os = "windows"))]
pub fn remove_task(cfg: &ScheduleConfig) -> Result<bool> {
    cfg.validate()?;
    Ok(false)
}

#[cfg(not(target_os = "windows"))]
pub fn task_exists(cfg: &ScheduleConfig) -> Result<bool> {
    cfg.validate()?;
    Ok(false)
}

#[cfg(not(target_os = "windows"))]
pub fn query_task_summary(cfg: &ScheduleConfig) -> Result<Option<String>> {
    cfg.validate()?;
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

        assert!(xml.contains("<StartBoundary>2026-01-01T00:00:00</StartBoundary>"));
        assert!(xml.contains("<ExecutionTimeLimit>PT1020S</ExecutionTimeLimit>"));
        let uid_pos = xml.find("<UserId>PC\\alice</UserId>").unwrap();
        let delay_pos = xml.find("<Delay>PT45S</Delay>").unwrap();
        assert!(uid_pos < delay_pos, "<UserId> must precede <Delay> per XSD");
        assert!(xml.contains("<RestartOnFailure>"));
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
    fn remove_task_by_name_rejects_wildcards_and_paths() {
        assert!(remove_task_by_name("*").is_err());
        assert!(remove_task_by_name(r"\Microsoft\Windows\Foo").is_err());
        assert!(remove_task_by_name("bad name").is_err());
    }

    #[test]
    fn quotes_windows_trailing_backslashes_and_escapes_xml() {
        assert_eq!(quote_windows_arg(r"C:\"), r#""C:\\""#);
        assert_eq!(quote_windows_arg(r"C:\my dir\"), r#""C:\my dir\\""#);
        assert_eq!(quote_windows_arg(r#"a"b"#), r#""a\"b""#);
    }

    #[test]
    fn encodes_utf16le_with_bom() {
        let bytes = encode_utf16le_bom("A");
        assert_eq!(bytes, vec![0xFF, 0xFE, b'A', 0x00]);
    }
}
