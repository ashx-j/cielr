//! Where `cielr run --print` keeps its thread: `<cielR home>/print/<run id>/`, a cielR home of
//! its own for the engine, apart from the sessions a `--resume` can open. The run holds
//! `print/<run id>.lock` from before its folder exists until after the folder is gone, so a
//! folder whose lock is free belongs to a run that was killed. Each `--print` start deletes
//! those folders, and old free lock files whose folder is gone.

use std::fs::{self, File};
use std::io;
use std::path::{Path, PathBuf};

use crate::limits;
use crate::session::{private_dir, private_file};

/// One `--print` run's folder, and the lock that marks it as in use.
pub struct PrintHome {
    dir: PathBuf,
    lock_path: PathBuf,
    lock: File,
}

impl PrintHome {
    /// Locks a new run folder under `home`, then deletes the folders of runs that were killed.
    /// Blocks.
    pub fn take(home: &Path) -> io::Result<PrintHome> {
        let print = home.join("print");
        private_dir(&print)?;
        let id = crate::engine::new_id();
        let lock_path = print.join(format!("{id}.lock"));
        let lock = private_file()
            .write(true)
            .create_new(true)
            .open(&lock_path)?;
        lock.try_lock().map_err(io::Error::from)?;
        sweep(&print);
        Ok(PrintHome {
            dir: print.join(id),
            lock_path,
            lock,
        })
    }

    /// The cielR home the engine gets for this run's thread.
    pub fn dir(&self) -> &Path {
        &self.dir
    }

    /// Deletes the run's folder and then its lock file. A failure leaves them for the next
    /// `--print` start. Blocks.
    pub fn remove(self) {
        let _ = fs::remove_dir_all(&self.dir);
        // Windows cannot delete a file that is open, so the lock goes first.
        drop(self.lock);
        let _ = fs::remove_file(&self.lock_path);
    }
}

/// Deletes each run folder in `print` whose lock no process holds, and its lock file. Also
/// deletes a free lock file with no folder, which a run that died before it made its folder or
/// after it deleted it leaves behind.
fn sweep(print: &Path) {
    let Ok(entries) = fs::read_dir(print) else {
        return;
    };
    for entry in entries.flatten() {
        let Ok(kind) = entry.file_type() else {
            continue;
        };
        let (lock_path, folder) = if kind.is_dir() {
            let mut lock_name = entry.file_name();
            lock_name.push(".lock");
            (print.join(lock_name), Some(entry.path()))
        } else if kind.is_file() && is_orphan_lock(&entry) {
            (entry.path(), None)
        } else {
            continue;
        };
        let Ok(lock) = private_file()
            .write(true)
            .create(folder.is_some())
            .truncate(false)
            .open(&lock_path)
        else {
            continue;
        };
        if lock.try_lock().is_ok() {
            if let Some(folder) = folder {
                let _ = fs::remove_dir_all(folder);
            }
            drop(lock);
            let _ = fs::remove_file(&lock_path);
        }
    }
}

/// Whether `entry` is a lock file with no run folder, older than
/// `limits::PRINT_ORPHAN_LOCK_AGE`. A younger one may belong to a run that has created it and
/// not yet locked it.
fn is_orphan_lock(entry: &fs::DirEntry) -> bool {
    let path = entry.path();
    let age = entry
        .metadata()
        .and_then(|metadata| metadata.modified())
        .ok()
        .and_then(|modified| modified.elapsed().ok());
    path.extension()
        .is_some_and(|extension| extension == "lock")
        && !path.with_extension("").exists()
        && age.is_some_and(|age| age > limits::PRINT_ORPHAN_LOCK_AGE)
}
