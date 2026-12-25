use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::Duration;

use anyhow::{Context, Result};
use serde::{Deserialize, Serialize};

use crate::atomic_file::{self, Access};

/// How often a running session rewrites its lease.
pub const REFRESH_INTERVAL: Duration = Duration::from_secs(20);
/// A lease older than this belongs to a session that is gone.
const LEASE_TTL: Duration = Duration::from_secs(60);
const _: () = assert!(LEASE_TTL.as_millis() > 2 * REFRESH_INTERVAL.as_millis());
const LEASE_FILE_PREFIX: &str = "session-";
const LEASE_FILE_SUFFIX: &str = ".json";

#[derive(Debug)]
pub struct SessionLease {
    path: PathBuf,
    record: LeaseRecord,
    /// Serializes refreshes against removal from a signal-handling thread.
    io: Arc<Mutex<()>>,
}

/// Removes a lease's file from another thread when the process is about to
/// exit, without racing a refresh that would recreate it.
#[derive(Debug)]
pub struct LeaseRemover {
    path: PathBuf,
    io: Arc<Mutex<()>>,
}

impl LeaseRemover {
    /// Remove the lease file and block further refreshes until the process
    /// exits.
    pub fn remove_for_exit(self) {
        let guard = lock(&self.io);
        let _ = std::fs::remove_file(&self.path);
        std::mem::forget(guard);
    }
}

fn lock(io: &Mutex<()>) -> MutexGuard<'_, ()> {
    io.lock().unwrap_or_else(|poisoned| poisoned.into_inner())
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct LeaseRecord {
    pid: u32,
    queue_path: PathBuf,
    cwd: Option<PathBuf>,
    updated_at_millis: u128,
}

impl SessionLease {
    pub fn start(queue_path: &Path, cwd: Option<&Path>) -> Result<Self> {
        let dir = lease_dir(queue_path)?;
        std::fs::create_dir_all(&dir)
            .with_context(|| format!("creating session lease dir {}", dir.display()))?;
        let path = dir.join(format!(
            "{LEASE_FILE_PREFIX}{}-{}{LEASE_FILE_SUFFIX}",
            std::process::id(),
            atomic_file::unique_suffix()
        ));
        let mut lease = Self {
            path,
            record: LeaseRecord {
                pid: std::process::id(),
                queue_path: queue_path.to_path_buf(),
                cwd: cwd.map(Path::to_path_buf),
                updated_at_millis: now_millis(),
            },
            io: Arc::default(),
        };
        lease.refresh()?;
        Ok(lease)
    }

    pub fn refresh(&mut self) -> Result<()> {
        let _io = lock(&self.io);
        self.record.updated_at_millis = now_millis();
        write_record_atomic(&self.path, &self.record)
    }

    /// Refresh the lease once it is [`REFRESH_INTERVAL`] old; cheap enough to
    /// call on every loop pass. The wall clock, unlike `Instant`, also counts
    /// time asleep, so a woken session refreshes at once. `refresh` advances
    /// the timestamp even when its write fails, so a failure is retried after
    /// another interval, not on the next pass.
    pub fn refresh_if_due(&mut self) -> Result<()> {
        let age = now_millis().abs_diff(self.record.updated_at_millis);
        if age >= REFRESH_INTERVAL.as_millis() {
            self.refresh()?;
        }
        Ok(())
    }

    pub fn remover(&self) -> LeaseRemover {
        LeaseRemover {
            path: self.path.clone(),
            io: self.io.clone(),
        }
    }
}

impl Drop for SessionLease {
    fn drop(&mut self) {
        let _ = std::fs::remove_file(&self.path);
    }
}

pub fn active_peer_count(queue_path: &Path) -> Result<usize> {
    let dir = lease_dir(queue_path)?;
    let Ok(entries) = std::fs::read_dir(&dir) else {
        return Ok(0);
    };
    let now = now_millis();
    let mut count = 0usize;
    for entry in entries.flatten() {
        let path = entry.path();
        // Skip other sessions' in-flight temp files: they hold a complete
        // record too, so reading them would count a session twice.
        let is_lease = path
            .file_name()
            .and_then(|name| name.to_str())
            .is_some_and(|name| {
                name.starts_with(LEASE_FILE_PREFIX) && name.ends_with(LEASE_FILE_SUFFIX)
            });
        if !is_lease {
            continue;
        }
        let Ok(bytes) = std::fs::read(&path) else {
            continue;
        };
        let Ok(record) = serde_json::from_slice::<LeaseRecord>(&bytes) else {
            continue;
        };
        if record.queue_path != queue_path {
            continue;
        }
        if now.saturating_sub(record.updated_at_millis) > LEASE_TTL.as_millis() {
            let _ = std::fs::remove_file(&path);
            continue;
        }
        count += 1;
    }
    Ok(count)
}

fn lease_dir(queue_path: &Path) -> Result<PathBuf> {
    let parent = queue_path
        .parent()
        .ok_or_else(|| anyhow::anyhow!("queue path has no parent: {}", queue_path.display()))?;
    Ok(parent.join("session-leases"))
}

fn write_record_atomic(path: &Path, record: &LeaseRecord) -> Result<()> {
    atomic_file::write(path, &serde_json::to_vec(record)?, Access::Inherit)
}

fn now_millis() -> u128 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_millis())
        .unwrap_or(0)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn active_peer_count_tracks_live_lease_and_drop_removes_it() {
        let temp = tempfile::tempdir().unwrap();
        let queue_path = temp.path().join("queue.json");

        let lease = SessionLease::start(&queue_path, Some(temp.path())).unwrap();
        assert_eq!(active_peer_count(&queue_path).unwrap(), 1);

        drop(lease);
        assert_eq!(active_peer_count(&queue_path).unwrap(), 0);
    }

    #[test]
    fn active_peer_count_ignores_stale_leases() {
        let temp = tempfile::tempdir().unwrap();
        let queue_path = temp.path().join("queue.json");
        let dir = lease_dir(&queue_path).unwrap();
        std::fs::create_dir_all(&dir).unwrap();
        let stale = dir.join("session-stale.json");
        let record = LeaseRecord {
            pid: 123,
            queue_path: queue_path.clone(),
            cwd: None,
            updated_at_millis: now_millis() - LEASE_TTL.as_millis() - 1,
        };
        write_record_atomic(&stale, &record).unwrap();

        assert_eq!(active_peer_count(&queue_path).unwrap(), 0);
        assert!(!stale.exists());
    }

    #[test]
    fn refresh_if_due_leaves_a_fresh_lease_unchanged() {
        let temp = tempfile::tempdir().unwrap();
        let queue_path = temp.path().join("queue.json");
        let mut lease = SessionLease::start(&queue_path, None).unwrap();
        lease.record.updated_at_millis -= 10_000;
        std::fs::write(&lease.path, b"untouched").unwrap();

        lease.refresh_if_due().unwrap();

        assert_eq!(std::fs::read(&lease.path).unwrap(), b"untouched");
    }

    #[test]
    fn refresh_if_due_rewrites_an_old_or_future_lease() {
        let temp = tempfile::tempdir().unwrap();
        let queue_path = temp.path().join("queue.json");
        let mut lease = SessionLease::start(&queue_path, None).unwrap();

        // A future timestamp is what a clock moved backwards leaves behind.
        for updated_at_millis in [now_millis() - 21_000, now_millis() + 3_600_000] {
            lease.record.updated_at_millis = updated_at_millis;
            write_record_atomic(&lease.path, &lease.record).unwrap();

            lease.refresh_if_due().unwrap();

            let bytes = std::fs::read(&lease.path).unwrap();
            let written: LeaseRecord = serde_json::from_slice(&bytes).unwrap();
            assert!(now_millis().abs_diff(written.updated_at_millis) < 10_000);
        }
    }

    #[test]
    fn failed_refresh_is_not_retried_until_the_next_interval() {
        let temp = tempfile::tempdir().unwrap();
        let queue_path = temp.path().join("queue.json");
        let mut lease = SessionLease::start(&queue_path, None).unwrap();
        // A file where the lease directory belongs makes the write fail.
        let dir = lease_dir(&queue_path).unwrap();
        std::fs::remove_dir_all(&dir).unwrap();
        std::fs::write(&dir, b"").unwrap();
        lease.record.updated_at_millis -= 21_000;
        assert!(lease.refresh_if_due().is_err());
        std::fs::remove_file(&dir).unwrap();

        lease.refresh_if_due().unwrap();
        assert!(!lease.path.exists());

        lease.record.updated_at_millis -= 21_000;
        lease.refresh_if_due().unwrap();
        assert!(lease.path.exists());
    }
}
