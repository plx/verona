//! The guard for an advisory file lock. Owned by #1178.

use std::fs::File;

/// A file that is locked until this guard drops. Dropping it unlocks the
/// file and leaves the file in place, so every process locks the same one.
///
/// A lock belongs to the open file, not to one descriptor. A child process
/// that another thread starts holds a duplicate descriptor from its fork
/// until its `exec`, so closing ours alone could leave the lock held.
#[derive(Debug)]
pub struct FileLock(File);

impl FileLock {
    /// Takes over `locked`, a file the caller has just locked. The caller
    /// chooses the lock mode, whether to wait, and the error for a failure.
    #[must_use]
    pub fn new(locked: File) -> Self {
        Self(locked)
    }

    /// The locked file, to read or write while the lock is held.
    #[must_use]
    pub fn file(&self) -> &File {
        &self.0
    }
}

impl Drop for FileLock {
    fn drop(&mut self) {
        #[expect(
            clippy::let_underscore_must_use,
            reason = "drop cannot report a failure, and the lock then ends when the last descriptor closes"
        )]
        let _ = self.0.unlock();
    }
}

#[cfg(test)]
mod tests {
    use std::fs::TryLockError;

    use super::*;

    #[test]
    fn an_inherited_descriptor_cannot_delay_the_next_holder() {
        let dir = tempfile::tempdir().unwrap();
        for (name, shared) in [("exclusive", false), ("shared", true)] {
            // `next` stays a plain file, so a child of another test can keep
            // its lock. Give each mode its own file.
            let path = dir.path().join(name);
            let file = File::create(&path).unwrap();
            let locked = if shared {
                file.try_lock_shared()
            } else {
                file.try_lock()
            };
            locked.unwrap();
            let owner = FileLock::new(file);
            // Model a launch between fork and exec without depending on its
            // timing.
            let inherited = owner.file().try_clone().unwrap();
            let next = File::open(&path).unwrap();
            assert!(matches!(next.try_lock(), Err(TryLockError::WouldBlock)));
            drop(owner);
            next.try_lock().unwrap();
            drop(inherited);
        }
    }
}
