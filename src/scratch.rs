//! Temp folders that never outlive their usefulness: removed when the owner
//! is done with them, and swept by the next run when the owner was killed.

use std::fs::File;
use std::path::{Path, PathBuf};

const PREFIX: &str = "resizer-";
const LOCK: &str = ".lock";

/// This process's temp folder. The lock on `.lock` is what tells a live
/// folder from an abandoned one: the system releases it however the process
/// ends, while a PID in the name could belong to someone else by now.
pub struct Scratch {
    dir: PathBuf,
    lock: Option<File>,
}

impl Scratch {
    /// Create `<temp>/resizer-<kind>-<pid>`, sweeping abandoned ones first.
    pub fn create(kind: &str) -> Result<Scratch, String> {
        let temp = std::env::temp_dir();
        sweep(&temp);
        let dir = temp.join(format!("{PREFIX}{kind}-{}", std::process::id()));
        std::fs::create_dir_all(&dir).map_err(|e| format!("scratch dir: {e}"))?;
        // Without a lock the folder still works; it is just never swept.
        let lock = File::create(dir.join(LOCK))
            .ok()
            .filter(|f| f.try_lock().is_ok());
        Ok(Scratch { dir, lock })
    }

    pub fn path(&self) -> &Path {
        &self.dir
    }
}

impl Drop for Scratch {
    fn drop(&mut self) {
        // Windows cannot delete an open file.
        self.lock = None;
        let _ = std::fs::remove_dir_all(&self.dir);
    }
}

/// Delete the folders of runs that ended without cleaning up. Only folders
/// with a lock file that nobody holds: anything else may be in use.
fn sweep(temp: &Path) {
    for entry in std::fs::read_dir(temp).into_iter().flatten().flatten() {
        if !entry.file_name().to_string_lossy().starts_with(PREFIX) {
            continue;
        }
        let abandoned =
            File::open(entry.path().join(LOCK)).is_ok_and(|lock| lock.try_lock().is_ok());
        if abandoned {
            let _ = std::fs::remove_dir_all(entry.path());
        }
    }
}
