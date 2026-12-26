//! The writer lock (TXN-8 to TXN-10).
//!
//! Two files make a turnstile: take `next`, take `write`, release `next`. A
//! waiting writer holds `next`, so a long job can see that someone is waiting
//! and cannot get back in ahead of them.

use crate::error::{IoContext, Result};
use std::fs::{File, OpenOptions, Permissions};
use std::io::ErrorKind;
use std::os::unix::fs::{MetadataExt, OpenOptionsExt, PermissionsExt};
use std::path::{Path, PathBuf};
use std::time::Duration;

const PATIENCE: Duration = Duration::from_secs(3);

pub struct Lock {
    next: File,
    write: File,
    dir: PathBuf,
}

/// Opens a file of the index for writing, creating it if needed.
///
/// The index holds the text of private mail, so its files are private too. But
/// a directory its group can write is meant to be shared, and then the group
/// must be able to write the files, whatever the umask of who creates them.
pub fn open_shared(dir: &Path, name: &str) -> Result<File> {
    let path = dir.join(name);
    let mut options = OpenOptions::new();
    options.write(true).mode(0o600);
    match options.clone().create_new(true).open(&path) {
        Ok(f) => {
            let of_dir = dir.metadata().at(dir)?;
            // Without the setgid bit the file may belong to another group,
            // which has no business reading this mail.
            let same = f.metadata().at(&path)?.gid() == of_dir.gid();
            if same && of_dir.permissions().mode() & 0o020 != 0 {
                f.set_permissions(Permissions::from_mode(0o660)).at(&path)?;
            }
            Ok(f)
        }
        Err(e) if e.kind() == ErrorKind::AlreadyExists => options.open(&path).at(&path),
        Err(e) => Err(e).at(&path),
    }
}

/// Releases the lock when dropped.
pub struct Guard<'a>(&'a Lock);

impl Lock {
    pub fn open(dir: &Path) -> Result<Self> {
        let open = |name: &str| open_shared(dir, name);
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
