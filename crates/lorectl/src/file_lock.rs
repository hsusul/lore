use std::fs::{File, TryLockError};

pub(crate) struct FileLock(File);

impl FileLock {
    pub(crate) fn try_acquire(file: File) -> Result<Self, TryLockError> {
        file.try_lock()?;
        Ok(Self(file))
    }
}

impl Drop for FileLock {
    fn drop(&mut self) {
        // A fork can retain the same open file description after we close our handle.
        let _ = self.0.unlock();
    }
}
