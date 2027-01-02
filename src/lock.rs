use anyhow::{Context, Result};
use std::fs::{File, OpenOptions, TryLockError};
use std::io::Write;
use std::path::Path;

/// OS kernel-enforced exclusive lockfile preventing concurrent runs from colliding on `.profile`.
/// Automatically released by the OS when dropped or if the process terminates unexpectedly.
pub struct RunLock {
    _file: File,
}

#[derive(Debug)]
pub enum LockError {
    AlreadyHeld,
    Io(anyhow::Error),
}

impl std::fmt::Display for LockError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            LockError::AlreadyHeld => write!(f, "Another tiktok-streak process is already running"),
            LockError::Io(e) => write!(f, "{e:#}"),
        }
    }
}

impl std::error::Error for LockError {}

impl RunLock {
    pub fn acquire(base_dir: &Path) -> std::result::Result<Self, LockError> {
        let path = base_dir.join(".run.lock");
        if let Ok(meta) = std::fs::symlink_metadata(&path)
            && meta.file_type().is_symlink()
        {
            return Err(LockError::Io(anyhow::anyhow!(
                "Refusing to open symlinked lockfile {}",
                path.display()
            )));
        }
        let mut options = OpenOptions::new();
        options.create(true).read(true).write(true).truncate(false);
        // Anybody who can open it could also hold the lock
        #[cfg(unix)]
        std::os::unix::fs::OpenOptionsExt::mode(&mut options, 0o600);
        let mut file = options
            .open(&path)
            .with_context(|| format!("Failed to open lockfile {}", path.display()))
            .map_err(LockError::Io)?;

        match file.try_lock() {
            Ok(()) => {
                let _ = file.set_len(0);
                let _ = writeln!(file, "pid={}", std::process::id());
                let _ = file.flush();
                Ok(Self { _file: file })
            }
            Err(TryLockError::WouldBlock) => Err(LockError::AlreadyHeld),
            Err(TryLockError::Error(err)) => Err(LockError::Io(
                anyhow::Error::new(err).context(format!("Failed locking {}", path.display())),
            )),
        }
    }

    pub fn acquire_anyhow(base_dir: &Path) -> Result<Self> {
        Self::acquire(base_dir).map_err(|e| anyhow::anyhow!("{e}"))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;
    use std::sync::Arc;
    use std::sync::atomic::{AtomicUsize, Ordering};

    #[test]
    fn lock_blocks_concurrent_acquisition_and_releases_on_drop() {
        let dir = std::env::temp_dir().join(format!("ts_lock_test_{}", std::process::id()));
        let _ = fs::create_dir_all(&dir);
        {
            let _first = RunLock::acquire(&dir).expect("first lock should succeed");
            assert!(matches!(
                RunLock::acquire(&dir),
                Err(LockError::AlreadyHeld)
            ));
        }
        let _after = RunLock::acquire(&dir).expect("lock should succeed after drop");
        drop(_after);
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn lock_propagates_io_error_for_missing_directory() {
        let missing = std::env::temp_dir()
            .join(format!("ts_missing_dir_{}", std::process::id()))
            .join("nested");
        assert!(matches!(RunLock::acquire(&missing), Err(LockError::Io(_))));
    }

    #[test]
    fn lock_allows_only_one_winner_under_thread_contention() {
        let dir = std::env::temp_dir().join(format!("ts_lock_race_{}", std::process::id()));
        let _ = fs::create_dir_all(&dir);
        let winners = Arc::new(AtomicUsize::new(0));
        let barrier = Arc::new(std::sync::Barrier::new(6));
        let mut handles = Vec::new();
        for _ in 0..6 {
            let d = dir.clone();
            let w = winners.clone();
            let b = barrier.clone();
            handles.push(std::thread::spawn(move || {
                b.wait();
                if let Ok(_guard) = RunLock::acquire(&d) {
                    w.fetch_add(1, Ordering::SeqCst);
                    std::thread::sleep(std::time::Duration::from_millis(40));
                }
            }));
        }
        for h in handles {
            h.join().unwrap();
        }
        assert_eq!(winners.load(Ordering::SeqCst), 1);
        let _ = fs::remove_dir_all(&dir);
    }
}
