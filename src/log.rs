//! What a run prints, also into `last-run.log` when it is scheduled.

use crate::config::{local_now_parts, local_time_now};
use std::fs::OpenOptions;
use std::io::Write;
use std::path::{Path, PathBuf};

pub const MAX_LOG_BYTES: u64 = 512 * 1024;

pub struct Logger {
    pub path: Option<PathBuf>,
    pub file: Option<std::fs::File>,
    pub opened: bool,
    pub bytes: u64,
    pub rotation_failed: bool,
}

impl Logger {
    pub fn open_file(p: &Path, write_header: bool) -> (Option<std::fs::File>, u64, bool) {
        let mut rotation_failed = false;
        if let Ok(meta) = std::fs::metadata(p)
            && meta.len() > MAX_LOG_BYTES
        {
            let mut backup_os = p.as_os_str().to_os_string();
            backup_os.push(".prev");
            let backup = PathBuf::from(backup_os);
            if let Err(err) = std::fs::rename(p, &backup) {
                let _ = writeln!(
                    std::io::stderr(),
                    "Warning: could not rotate log file {} -> {}: {err}",
                    p.display(),
                    backup.display()
                );
                rotation_failed = true;
            }
        }
        let mut opts = OpenOptions::new();
        opts.create(true).append(true);
        // It has the names of your friends
        #[cfg(unix)]
        std::os::unix::fs::OpenOptionsExt::mode(&mut opts, 0o600);
        let mut f = match opts.open(p) {
            Ok(f) => f,
            Err(err) => {
                let _ = writeln!(
                    std::io::stderr(),
                    "Warning: could not open log file {}: {err}",
                    p.display()
                );
                return (None, 0, rotation_failed);
            }
        };
        let mut bytes = f.metadata().map(|m| m.len()).unwrap_or(0);
        if write_header {
            let (date, time) = local_now_parts();
            let hdr = format!("\n--- run {date} {time} ---\n");
            if f.write_all(hdr.as_bytes()).is_ok() {
                bytes = bytes.saturating_add(hdr.len() as u64);
            }
        }
        (Some(f), bytes, rotation_failed)
    }

    pub fn new(path: Option<&Path>) -> Self {
        Self {
            path: path.map(Path::to_path_buf),
            file: None,
            opened: false,
            bytes: 0,
            rotation_failed: false,
        }
    }

    pub fn ensure_open(&mut self) {
        if self.opened {
            return;
        }
        self.opened = true;
        if let Some(ref p) = self.path {
            let (file, bytes, rotation_failed) = Self::open_file(p, true);
            self.file = file;
            self.bytes = bytes;
            self.rotation_failed = rotation_failed;
        }
    }

    /// Starts a new run cycle, clearing any earlier transient rotation failure so long-running
    /// daemons retry log rotation instead of growing the log file indefinitely.
    pub fn new_cycle(&mut self) {
        self.rotation_failed = false;
        self.rotate_if_needed();
    }

    pub fn rotate_if_needed(&mut self) {
        let Some(ref p) = self.path else {
            return;
        };
        if !self.opened || self.rotation_failed {
            return;
        }
        if self.bytes > MAX_LOG_BYTES {
            self.file = None;
            let (file, bytes, failed) = Self::open_file(p, false);
            self.file = file;
            self.bytes = bytes;
            self.rotation_failed = failed;
        }
    }

    pub fn write_line(&mut self, line: &str) {
        self.ensure_open();
        self.rotate_if_needed();
        if let Some(f) = &mut self.file
            && f.write_all(line.as_bytes()).is_ok()
        {
            self.bytes = self.bytes.saturating_add(line.len() as u64);
        }
    }

    /// Only on the screen. Unlike `println!` this goes on when the terminal is gone.
    pub fn show(msg: &str) {
        if cfg!(test) {
            return println!("{msg}"); // the only one that `cargo test` can hide
        }
        let _ = writeln!(std::io::stdout(), "{msg}");
    }

    pub fn info(&mut self, msg: &str) {
        Self::show(msg);
        if self.path.is_some() {
            let line = format!("[{}] {msg}\n", local_time_now());
            self.write_line(&line);
        }
    }

    pub fn error(&mut self, msg: &str) {
        if cfg!(test) {
            eprintln!("{msg}");
        } else {
            let _ = writeln!(std::io::stderr(), "{msg}");
        }
        if self.path.is_some() {
            let line = format!("[{}] ERROR: {msg}\n", local_time_now());
            self.write_line(&line);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn logger_rotates_file_above_max_bytes() {
        let dir = std::env::temp_dir().join(format!("ts_log_rot_{}", std::process::id()));
        let _ = std::fs::create_dir_all(&dir);
        let log_path = dir.join("test.log");
        let prev_path = dir.join("test.log.prev");
        let _ = std::fs::remove_file(&log_path);
        let _ = std::fs::remove_file(&prev_path);

        let mut logger = Logger::new(Some(&log_path));
        let big = "x".repeat(600 * 1024);
        logger.info(&big);
        assert!(!prev_path.exists());
        // Next write detects size > MAX_LOG_BYTES and rotates into test.log.prev
        logger.info("after rotation");
        assert!(prev_path.exists());
        let new_contents = std::fs::read_to_string(&log_path).unwrap();
        assert!(new_contents.contains("after rotation"));
        drop(logger);
        let _ = std::fs::remove_dir_all(&dir);
    }
}
