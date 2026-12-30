//! Crash-safe file writes.

use std::fs::{self, File};
use std::io::Write;
use std::path::{Path, PathBuf};

use crate::error::{IoContext, Result};

pub fn create_dirs(path: &Path) -> Result<()> {
    fs::create_dir_all(path).at("creating", path)
}

/// Replaces `path` in one step: after a crash it has either the old contents or the new ones.
pub fn write_atomic(path: &Path, data: &[u8]) -> Result<()> {
    let mut tmp = path.as_os_str().to_owned();
    tmp.push(".new");
    let tmp = PathBuf::from(tmp);
    write_synced(&tmp, data)?;
    fs::rename(&tmp, path).at("replacing", path)?;
    sync_parent(path)
}

pub fn write_synced(path: &Path, data: &[u8]) -> Result<()> {
    let mut file = File::create(path).at("creating", path)?;
    file.write_all(data).at("writing", path)?;
    file.sync_all().at("syncing", path)
}

pub fn sync_dir(path: &Path) -> Result<()> {
    let dir = File::open(path).at("opening", path)?;
    dir.sync_all().at("syncing", path)
}

/// Makes a rename inside the parent directory survive a crash.
pub fn sync_parent(path: &Path) -> Result<()> {
    path.parent().map_or(Ok(()), sync_dir)
}

/// Deletes a file or a whole directory. It's fine if it doesn't exist.
pub fn remove_any(path: &Path) -> Result<()> {
    let result = match fs::symlink_metadata(path) {
        Ok(m) if m.is_dir() => fs::remove_dir_all(path),
        Ok(_) => fs::remove_file(path),
        Err(e) => Err(e),
    };
    match result {
        Err(e) if e.kind() != std::io::ErrorKind::NotFound => Err(e).at("deleting", path),
        _ => Ok(()),
    }
}
