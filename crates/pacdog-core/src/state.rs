//! What's installed, kept in memory during a transaction so it isn't read again for every package.

use std::collections::{BTreeMap, BTreeSet};

use crate::db::{Db, Installed};
use crate::error::Result;
use crate::files::FileList;
use crate::meta::Meta;
use crate::root::Root;
use crate::types::{PkgName, RelPath};

pub struct State<'a> {
    pub db: Db<'a>,
    pub installed: Installed,
    owners: BTreeMap<RelPath, BTreeSet<PkgName>>,
}

impl<'a> State<'a> {
    pub fn load(root: &'a Root) -> Result<Self> {
        let db = Db::new(root);
        let mut state = State {
            db,
            installed: db.installed()?,
            owners: BTreeMap::new(),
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
