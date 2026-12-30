//! The local database: one directory per installed package, holding `meta.toml` and `files`.

use std::collections::BTreeMap;
use std::fs::{self, File};
use std::io;
use std::path::PathBuf;

use rustix::fs::{CWD, FlockOperation, RenameFlags, flock, renameat_with};

use crate::error::{Error, IoContext, Result};
use crate::files::FileList;
use crate::fsutil::{create_dirs, remove_any, sync_dir, write_atomic, write_synced};
use crate::meta::Meta;
use crate::root::Root;
use crate::types::{PkgName, Reason, RelPath};

pub type Installed = BTreeMap<PkgName, Meta>;

#[derive(Clone, Copy)]
pub struct Db<'a> {
    root: &'a Root,
}

/// Held while something writes. Released when dropped.
#[derive(Debug)]
pub struct Lock(#[allow(dead_code)] File);

impl<'a> Db<'a> {
    pub fn new(root: &'a Root) -> Self {
        Db { root }
    }

    /// Takes the write lock, or fails at once if another pacdog has it. Readers don't need it.
    pub fn lock(&self) -> Result<Lock> {
        let path = self.root.lock();
        create_dirs(&self.root.local_db())?;
        let file = File::create(&path).at("opening", &path)?;
        match flock(&file, FlockOperation::NonBlockingLockExclusive) {
            Ok(()) => {}
            Err(rustix::io::Errno::WOULDBLOCK) => {
                return Err(Error::other("another pacdog is running (db.lck is locked)"));
            }
            Err(e) => return Err(e).at("locking", &path),
        }
        self.finish_swaps()?;
        Ok(Lock(file))
    }

    /// Whether some pacdog is writing right now.
    pub fn is_locked(&self) -> bool {
        File::open(self.root.lock())
            .is_ok_and(|f| flock(&f, FlockOperation::NonBlockingLockShared).is_err())
    }

    pub fn installed(&self) -> Result<Installed> {
        let dir = self.root.local_db();
        let mut all = Installed::new();
        let entries = match fs::read_dir(&dir) {
            Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(all),
            entries => entries.at("reading", &dir)?,
        };
        for entry in entries {
            let name = entry.at("reading", &dir)?.file_name();
            // Dot names are entries that were being written when something crashed.
            let Some(name) = name.to_str().filter(|n| !n.starts_with('.')) else {
                continue;
            };
            let name: PkgName = name
                .parse()
                .map_err(|e| Error::invalid(dir.join(name), e))?;
            if let Some(meta) = self.get(&name)? {
                all.insert(name, meta);
            }
        }
        Ok(all)
    }

    pub fn get(&self, name: &PkgName) -> Result<Option<Meta>> {
        let path = self.entry(name).join("meta.toml");
        let text = match fs::read_to_string(&path) {
            Err(e) if e.kind() == io::ErrorKind::NotFound && !self.entry(name).exists() => {
                return Ok(None);
            }
            text => text.at("reading", &path)?,
        };
        let meta = Meta::parse(&text).map_err(|e| Error::invalid(&path, e))?;
        if meta.pkg.name != *name {
            return Err(Error::invalid(
                &path,
                "the name doesn't match the directory",
            ));
        }
        Ok(Some(meta))
    }

    pub fn require(&self, name: &PkgName) -> Result<Meta> {
        self.get(name)?
            .ok_or_else(|| Error::NotInstalled(name.clone()))
    }

    pub fn files(&self, name: &PkgName) -> Result<FileList> {
        let path = self.entry(name).join("files");
        let text = fs::read_to_string(&path).at("reading", &path)?;
        FileList::parse(&text).map_err(|e| Error::invalid(&path, e))
    }

    /// Every installed path and the packages that own it. Only directories have several owners.
    pub fn owners(&self) -> Result<BTreeMap<RelPath, Vec<PkgName>>> {
        let mut owners: BTreeMap<RelPath, Vec<PkgName>> = BTreeMap::new();
        for name in self.installed()?.into_keys() {
            for path in self.files(&name)?.0.into_keys() {
                owners.entry(path).or_default().push(name.clone());
            }
        }
        Ok(owners)
    }

    /// Adds or replaces an entry in one step.
    pub fn write(&self, meta: &Meta, files: &FileList) -> Result<()> {
        let entry = self.entry(&meta.pkg.name);
        let new = self.temp(&meta.pkg.name, "new");
        remove_any(&new)?;
        create_dirs(&new)?;
        write_synced(&new.join("meta.toml"), meta.to_toml()?.as_bytes())?;
        write_synced(&new.join("files"), files.to_text().as_bytes())?;
        sync_dir(&new)?;

        if entry.exists() {
            // rename() can't replace a directory that has something in it, so swap the two.
            match renameat_with(CWD, &new, CWD, &entry, RenameFlags::EXCHANGE) {
                Ok(()) => {}
                Err(rustix::io::Errno::INVAL | rustix::io::Errno::NOSYS) => {
                    // The filesystem can't swap. finish_swaps() covers a crash in between.
                    let old = self.temp(&meta.pkg.name, "old");
                    remove_any(&old)?;
                    fs::rename(&entry, &old).at("renaming", &entry)?;
                    fs::rename(&new, &entry).at("replacing", &entry)?;
                    remove_any(&old)?;
                }
                Err(e) => return Err(e).at("replacing", &entry),
            }
            remove_any(&new)?;
        } else {
            fs::rename(&new, &entry).at("creating", &entry)?;
        }
        sync_dir(&self.root.local_db())
    }

    pub fn set_reason(&self, name: &PkgName, reason: Reason) -> Result<()> {
        let mut meta = self.require(name)?;
        meta.reason = reason;
        let path = self.entry(name).join("meta.toml");
        write_atomic(&path, meta.to_toml()?.as_bytes())
    }

    pub fn remove(&self, name: &PkgName) -> Result<()> {
        // Rename first, so a crash can't leave half an entry.
        let gone = self.temp(name, "new");
        remove_any(&gone)?;
        let entry = self.entry(name);
        fs::rename(&entry, &gone).at("deleting", &entry)?;
        remove_any(&gone)?;
        sync_dir(&self.root.local_db())
    }

    fn entry(&self, name: &PkgName) -> PathBuf {
        self.root.local_db().join(name.as_str())
    }

    fn temp(&self, name: &PkgName, suffix: &str) -> PathBuf {
        self.root.local_db().join(format!(".{name}.{suffix}"))
    }

    /// Puts back an entry that was set aside for a swap that never finished.
    fn finish_swaps(&self) -> Result<()> {
        let dir = self.root.local_db();
        for entry in fs::read_dir(&dir).at("reading", &dir)? {
            let old = entry.at("reading", &dir)?.path();
            let name = old.file_name().and_then(|n| n.to_str());
            let Some(name) = name.and_then(|n| n.strip_prefix('.')?.strip_suffix(".old")) else {
                continue;
            };
            if dir.join(name).exists() {
                remove_any(&old)?;
            } else {
                fs::rename(&old, dir.join(name)).at("restoring", &old)?;
            }
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::meta::tests::meta;

    fn list(paths: &[&str]) -> FileList {
        let text: String = paths
            .iter()
            .map(|p| format!("d\t0755\t0:0\t-\t{p}\n"))
            .collect();
        FileList::parse(&text).unwrap()
    }

    #[test]
    fn write_read_replace_remove() {
        let tmp = tempfile::tempdir().unwrap();
        let root = Root::new(tmp.path()).unwrap();
        let db = Db::new(&root);
        assert!(db.installed().unwrap().is_empty());

        let _lock = db.lock().unwrap();
        let zlib: PkgName = "zlib".parse().unwrap();
        db.write(&meta("zlib", "1.3.1"), &list(&["usr"])).unwrap();
        db.write(&meta("zlib", "1.3.2"), &list(&["usr", "usr/lib"]))
            .unwrap();
        db.write(&meta("xz", "5.8"), &list(&["usr"])).unwrap();
        assert_eq!(db.require(&zlib).unwrap().pkg.version.as_str(), "1.3.2");
        assert_eq!(db.files(&zlib).unwrap().0.len(), 2);
        assert_eq!(db.owners().unwrap()[&RelPath::new("usr").unwrap()].len(), 2);

        db.set_reason(&zlib, Reason::Dependency).unwrap();
        assert_eq!(db.require(&zlib).unwrap().reason, Reason::Dependency);

        db.remove(&zlib).unwrap();
        assert!(db.get(&zlib).unwrap().is_none());
        let left: Vec<_> = fs::read_dir(root.local_db()).unwrap().collect();
        assert_eq!(left.len(), 1, "no temporary entries stay behind");
    }

    #[test]
    fn second_writer_is_refused() {
        let tmp = tempfile::tempdir().unwrap();
        let root = Root::new(tmp.path()).unwrap();
        let lock = Db::new(&root).lock().unwrap();
        assert!(Db::new(&root).lock().is_err());
        drop(lock);
        assert!(Db::new(&root).lock().is_ok());
    }

    #[test]
    fn unfinished_swap_is_put_back() {
        let tmp = tempfile::tempdir().unwrap();
        let root = Root::new(tmp.path()).unwrap();
        let db = Db::new(&root);
        drop(db.lock().unwrap());
        db.write(&meta("zlib", "1"), &list(&["usr"])).unwrap();
        fs::rename(
            root.local_db().join("zlib"),
            root.local_db().join(".zlib.old"),
        )
        .unwrap();
        assert!(db.installed().unwrap().is_empty());
        let _lock = db.lock().unwrap();
        assert_eq!(db.installed().unwrap().len(), 1);
    }
}
