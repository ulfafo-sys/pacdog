//! What's installed, kept in memory during a transaction so it isn't read again for every package.

use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::io;
use std::path::Path;

use crate::db::{Db, Installed};
use crate::error::{Error, IoContext, Result};
use crate::files::{FileKind, FileList, escape, unescape};
use crate::fsutil::write_atomic;
use crate::meta::{Meta, PkgInfo};
use crate::root::Root;
use crate::sonames;
use crate::types::{PkgName, RelPath};

pub struct State<'a> {
    pub db: Db<'a>,
    pub installed: Installed,
    owners: BTreeMap<RelPath, BTreeSet<PkgName>>,
    root: &'a Root,
    /// Old libraries that no package owns anymore, kept because something still links to them.
    /// Without this, upgrading readline would break bash, and builds need bash.
    preserved: BTreeSet<RelPath>,
}

impl<'a> State<'a> {
    pub fn load(root: &'a Root) -> Result<Self> {
        let db = Db::new(root);
        let mut state = State {
            db,
            installed: db.installed()?,
            owners: BTreeMap::new(),
            root,
            preserved: read_preserved(root)?,
        };
        let names: Vec<PkgName> = state.installed.keys().cloned().collect();
        for name in names {
            let files = db.files(&name)?;
            state.own(&name, &files);
        }
        Ok(state)
    }

    /// Some package other than `name` that owns `path`.
    pub fn other_owner(&self, path: &RelPath, name: &PkgName) -> Option<&PkgName> {
        self.owners.get(path)?.iter().find(|owner| *owner != name)
    }

    /// Writes a new or changed package to the database.
    pub fn record(&mut self, meta: Meta, files: &FileList) -> Result<()> {
        let name = meta.pkg.name.clone();
        let old = self.files(&name)?;
        self.db.write(&meta, files)?;
        self.disown(&name, &old);
        self.own(&name, files);
        self.installed.insert(name, meta);
        Ok(())
    }

    pub fn is_preserved(&self, path: &RelPath) -> bool {
        self.preserved.contains(path)
    }

    /// Whether the library is there without belonging to a package. That's normal while part of
    /// the system isn't managed by pacdog. Preserved libraries don't count.
    pub fn is_library_on_disk(&self, soname: &str) -> bool {
        ["usr/lib", "usr/lib64"].iter().any(|dir| {
            let path = RelPath::new(Path::new(dir).join(soname));
            path.is_ok_and(|p| !self.is_preserved(&p) && self.root.path(&p).exists())
        })
    }

    /// Picks the libraries out of `gone`, which `name` is about to lose, that other packages still
    /// need, and puts them on the list. `new` is the version of the package replacing them.
    pub fn preserve(&mut self, new: &PkgInfo, gone: &FileList) -> Result<BTreeSet<RelPath>> {
        let mut keep = BTreeSet::new();
        for (path, entry) in &gone.0 {
            let Some(file) = path.as_path().file_name().and_then(|f| f.to_str()) else {
                continue;
            };
            if new.sonames_provided.iter().any(|s| s == file)
                || !sonames::needed_from(&self.installed, &new.name, file)
            {
                continue;
            }
            keep.insert(path.clone());
            // libfoo.so.1 is usually a symlink to libfoo.so.1.2.3, so that has to stay too.
            if let FileKind::Symlink(target) = &entry.kind {
                let target = path.as_path().with_file_name(target);
                keep.extend(RelPath::new(target).ok().filter(|t| gone.0.contains_key(t)));
            }
        }
        if !keep.is_empty() {
            self.preserved.extend(keep.iter().cloned());
            self.write_preserved()?;
        }
        Ok(keep)
    }

    /// Takes the preserved libraries nothing needs anymore off the list, and returns the ones
    /// that should be deleted.
    pub fn release(&mut self) -> Result<Vec<RelPath>> {
        let provided = sonames::provided(&self.installed);
        let needed: BTreeSet<&str> = self
            .installed
            .values()
            .flat_map(|m| &m.pkg.sonames_needed)
            .map(String::as_str)
            .filter(|s| !provided.contains(s))
            .collect();
        let mut keep: BTreeSet<RelPath> = BTreeSet::new();
        for path in &self.preserved {
            let file = path.as_path().file_name().and_then(|f| f.to_str());
            if file.is_some_and(|f| needed.contains(f)) {
                keep.insert(path.clone());
                if let Ok(target) = fs::read_link(self.root.path(path)) {
                    keep.extend(RelPath::new(path.as_path().with_file_name(target)).ok());
                }
            }
        }
        let (keep, free): (BTreeSet<_>, BTreeSet<_>) = std::mem::take(&mut self.preserved)
            .into_iter()
            .partition(|p| keep.contains(p));
        self.preserved = keep;
        if !free.is_empty() {
            self.write_preserved()?;
        }
        // A package may have come back that owns the file, as after a rollback.
        Ok(free
            .into_iter()
            .filter(|p| !self.owners.contains_key(p))
            .collect())
    }

    fn write_preserved(&self) -> Result<()> {
        let escaped = |p: &RelPath| escape(p.as_path().as_os_str()) + "\n";
        let text: String = self.preserved.iter().map(escaped).collect();
        write_atomic(&self.root.preserved(), text.as_bytes())
    }

    /// Deletes a package from the database.
    pub fn forget(&mut self, name: &PkgName) -> Result<()> {
        let files = self.files(name)?;
        self.db.remove(name)?;
        self.disown(name, &files);
        self.installed.remove(name);
        Ok(())
    }

    /// The files of an installed package, or an empty list if it isn't installed.
    pub fn files(&self, name: &PkgName) -> Result<FileList> {
        if self.installed.contains_key(name) {
            self.db.files(name)
        } else {
            Ok(FileList::default())
        }
    }

    fn own(&mut self, name: &PkgName, files: &FileList) {
        for path in files.0.keys() {
            let owners = self.owners.entry(path.clone()).or_default();
            owners.insert(name.clone());
        }
    }

    fn disown(&mut self, name: &PkgName, files: &FileList) {
        for path in files.0.keys() {
            if let Some(owners) = self.owners.get_mut(path) {
                owners.remove(name);
                if owners.is_empty() {
                    self.owners.remove(path);
                }
            }
        }
    }
}

fn read_preserved(root: &Root) -> Result<BTreeSet<RelPath>> {
    let path = root.preserved();
    let text = match fs::read_to_string(&path) {
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(BTreeSet::new()),
        text => text.at("reading", &path)?,
    };
    text.lines()
        .map(|line| RelPath::new(unescape(line)?))
        .collect::<Result<_, String>>()
        .map_err(|e| Error::invalid(&path, e))
}
