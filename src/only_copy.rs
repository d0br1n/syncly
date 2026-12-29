//! Two copies would each try to take over the computer's sound.

use std::fs::{File, TryLockError};
use std::path::Path;

/// Whether no other copy of the program is running. If so, no other can until this one has really ended, which is only
/// after it has given the computer its sound back.
pub fn is_the_only_copy(lock: &Path) -> bool {
    let folder = lock.parent().unwrap_or(Path::new("."));
    let file = match std::fs::create_dir_all(folder).and_then(|()| File::create(lock)) {
        Ok(file) => file,
        // Better to run without the check than not at all.
        Err(e) => {
            log::warn!("could not create {}: {e}", lock.display());
            return true;
        }
    };
    match file.try_lock() {
        // The system closes it when the program has ended.
        Ok(()) => std::mem::forget(file),
        Err(TryLockError::WouldBlock) => return false,
        Err(TryLockError::Error(e)) => log::warn!("could not lock {}: {e}", lock.display()),
    }
    true
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn there_is_one_at_a_time_unless_that_cannot_be_told() {
        let folder = std::env::temp_dir().join(format!("syncly-copies-{}", std::process::id()));
        let lock = folder.join("running.lock");
        assert!(is_the_only_copy(&lock));
        assert!(!is_the_only_copy(&lock) && !is_the_only_copy(&lock));
        // A folder in its place cannot be opened as a file.
        assert!(is_the_only_copy(&folder));
        std::fs::remove_dir_all(folder).unwrap();
    }
}
