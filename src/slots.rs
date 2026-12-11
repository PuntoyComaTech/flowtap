//! Cross-process generation slots: at most `concurrency` generations run at once across
//! every flowtap process (CLI, MCP server, the factory daemon), using advisory file locks.

use std::fs::File;
use std::path::Path;
use std::time::Duration;

use crate::error::{Error, Result};

/// A held slot; released on drop.
#[derive(Debug)]
pub struct Slot {
    file: File,
    pub index: u32,
}

impl Drop for Slot {
    fn drop(&mut self) {
        let _ = self.file.unlock();
    }
}

/// Take one of `concurrency` slots in `dir`, waiting up to `wait`.
pub async fn acquire(dir: &Path, concurrency: u32, wait: Duration) -> Result<Slot> {
    std::fs::create_dir_all(dir)?;
    let deadline = tokio::time::Instant::now() + wait;
    loop {
        for i in 0..concurrency.max(1) {
            let path = dir.join(format!("generation-{i}.lock"));
            let file = std::fs::OpenOptions::new()
                .create(true)
                .truncate(false)
                .write(true)
                .open(&path)?;
            if file.try_lock().is_ok() {
                return Ok(Slot { file, index: i });
            }
        }
        if tokio::time::Instant::now() >= deadline {
            return Err(Error::Busy(format!(
                "{} generation(s) already running (spend.concurrency = {concurrency})",
                concurrency.max(1)
            )));
        }
        tokio::time::sleep(Duration::from_millis(500)).await;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn one_slot_at_a_time() {
        let dir = tempfile::tempdir().unwrap();
        let a = acquire(dir.path(), 1, Duration::ZERO).await.unwrap();
        assert!(matches!(
            acquire(dir.path(), 1, Duration::ZERO).await,
            Err(Error::Busy(_))
        ));
        drop(a);
        assert!(acquire(dir.path(), 1, Duration::ZERO).await.is_ok());
    }

    #[tokio::test]
    async fn two_slots() {
        let dir = tempfile::tempdir().unwrap();
        let a = acquire(dir.path(), 2, Duration::ZERO).await.unwrap();
        let b = acquire(dir.path(), 2, Duration::ZERO).await.unwrap();
        assert_ne!(a.index, b.index);
        assert!(acquire(dir.path(), 2, Duration::ZERO).await.is_err());
    }
}
