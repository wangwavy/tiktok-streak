//! Window-less launcher for scheduled runs.
//!
//! Task Scheduler's "Hidden" flag only hides the task from its own UI. A console program started by
//! a task still gets a visible console window, so the scheduled task starts this GUI-subsystem
//! launcher instead. It runs the sibling `tiktok-streak` binary with no console window at all,
//! waits for it, and exits with the same exit code so `RestartOnFailure` and `--retry` still work.
//! Output isn't lost: scheduled runs always pass `--log-file`.
#![cfg_attr(windows, windows_subsystem = "windows")]

use std::process::{Command, Stdio};

#[cfg(windows)]
#[path = "../job_object.rs"]
mod job_object;

/// `CREATE_NO_WINDOW`: the child gets a console that is never shown, and so does everything it spawns.
#[cfg(windows)]
const CREATE_NO_WINDOW: u32 = 0x0800_0000;

fn main() {
    let Ok(me) = std::env::current_exe() else {
        std::process::exit(2);
    };
    let target = me.with_file_name(if cfg!(windows) {
        "tiktok-streak.exe"
    } else {
        "tiktok-streak"
    });

    let mut cmd = Command::new(target);
    cmd.args(std::env::args_os().skip(1))
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null());
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        cmd.creation_flags(CREATE_NO_WINDOW);
    }

    let Ok(mut child) = cmd.spawn() else {
        std::process::exit(127);
    };
    // When Task Scheduler ends this launcher, the run and its browser have to end too
    #[cfg(windows)]
    let _job = job_object::JobGuard::attach(child.id());

    let code = child.wait().ok().and_then(|status| status.code());
    std::process::exit(code.unwrap_or(1));
}
