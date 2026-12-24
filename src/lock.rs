//! The writer lock (TXN-8 to TXN-10).
//!
//! Two files make a turnstile: take `next`, take `write`, release `next`. A
//! waiting writer holds `next`, so a long job can see that someone is waiting
//! and cannot get back in ahead of them.

use crate::error::{IoContext, Result};
use std::fs::{File, OpenOptions};
use std::os::unix::fs::OpenOptionsExt;
use std::path::{Path, PathBuf};
use std::time::Duration;

const PATIENCE: Duration = Duration::from_secs(3);

pub struct Lock {
    next: File,
    write: File,
    dir: PathBuf,
}

/// Releases the lock when dropped.
pub struct Guard<'a>(&'a Lock);

impl Lock {
    pub fn open(dir: &Path) -> Result<Self> {
        let open = |name: &str| {
            let path = dir.join(name);
            OpenOptions::new()
                .create(true)
                .truncate(false)
                .write(true)
                .mode(0o600)
                .open(&path)
                .at(&path)
        };
        Ok(Lock {
            next: open("lock.next")?,
            write: open("lock.write")?,
            dir: dir.to_owned(),
        })
    }

    /// Waits for the lock, telling the user if that takes a while (TXN-2).
    pub fn acquire(&self) -> Result<Guard<'_>> {
        let (done, wait) = std::sync::mpsc::channel::<()>();
        std::thread::scope(|scope| {
            scope.spawn(move || {
                if wait.recv_timeout(PATIENCE) == Err(std::sync::mpsc::RecvTimeoutError::Timeout) {
                    eprintln!("Waiting for another process to finish writing to the database...");
                }
            });
            let result = self.next.lock().and_then(|()| {
                let got = self.write.lock();
                self.next.unlock()?;
                got
            });
            drop(done);
            result.at(&self.dir)
        })?;
        Ok(Guard(self))
    }

    /// Whether another writer is waiting for us.
    pub fn wanted(&self) -> bool {
        match self.next.try_lock() {
            Ok(()) => {
                let _ = self.next.unlock();
                false
            }
            Err(_) => true,
        }
    }
}

impl Drop for Guard<'_> {
    fn drop(&mut self) {
        let _ = self.0.write.unlock();
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Instant;

    #[test]
    fn lock_is_fair() {
        let dir = tempfile::tempdir().unwrap();
        let hog = Lock::open(dir.path()).unwrap();
        let first = hog.acquire().unwrap();
        assert!(!hog.wanted());
        std::thread::scope(|s| {
            let waiter = s.spawn(|| {
                let lock = Lock::open(dir.path()).unwrap();
                let _g = lock.acquire().unwrap();
                Instant::now()
            });
            while !hog.wanted() {
                std::thread::yield_now();
            }
            drop(first);
            // Asking again at once must still let the waiter go first.
            let _again = hog.acquire().unwrap();
            let mine = Instant::now();
            assert!(waiter.join().unwrap() <= mine);
        });
    }
}
