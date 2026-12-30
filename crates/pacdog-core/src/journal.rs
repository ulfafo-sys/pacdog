//! A note on disk about what a transaction is doing, so the next run can clean up after a crash.

use std::fs;
use std::io;

use serde::{Deserialize, Serialize};
use toml::value::Datetime;

use crate::error::{Error, IoContext, Result};
use crate::fsutil::{remove_any, sync_parent, write_atomic};
use crate::meta::now;
use crate::root::Root;
use crate::types::{PkgName, Reason};

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct Journal {
    pub started: Datetime,
    /// What was still to be done, in words.
    pub remaining: Vec<String>,
    /// Set only while a package's files are being changed.
    pub current: Option<Current>,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(tag = "action", rename_all = "lowercase")]
pub enum Current {
    /// Files are being written next to their final names. Nothing has been replaced yet.
    Staging {
        name: PkgName,
        /// The package file.
        package: String,
        /// Directories that didn't exist before, escaped as in the `files` list.
        new_dirs: Vec<String>,
    },
    /// Files are being swapped in. From here on the only way is forward.
    Installing {
        name: PkgName,
        package: String,
        reason: Reason,
    },
    Removing {
        name: PkgName,
        nosave: bool,
    },
}

impl Journal {
    pub fn new() -> Self {
        Journal {
            started: now(),
            remaining: Vec::new(),
            current: None,
        }
    }

    pub fn read(root: &Root) -> Result<Option<Journal>> {
        let path = root.journal();
        match fs::read_to_string(&path) {
            Ok(text) => toml::from_str(&text)
                .map(Some)
                .map_err(|e| Error::invalid(&path, e)),
            Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(None),
            Err(e) => Err(e).at("reading", &path),
        }
    }

    pub fn write(&self, root: &Root) -> Result<()> {
        let text = toml::to_string(self).map_err(|e| Error::other(e.to_string()))?;
        write_atomic(&root.journal(), text.as_bytes())
    }

    pub fn delete(root: &Root) -> Result<()> {
        remove_any(&root.journal())?;
        sync_parent(&root.journal())
    }
}

impl Default for Journal {
    fn default() -> Self {
        Self::new()
    }
}
