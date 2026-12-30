use std::io;
use std::path::{Path, PathBuf};

use crate::types::PkgName;

pub type Result<T, E = Error> = std::result::Result<T, E>;

#[derive(Debug, thiserror::Error)]
pub enum Error {
    #[error("{what} {}: {source}", path.display())]
    Io {
        what: &'static str,
        path: PathBuf,
        source: io::Error,
    },
    /// A file whose contents break the rules.
    #[error("{}: {msg}", path.display())]
    Invalid { path: PathBuf, msg: String },
    #[error("package '{0}' is not installed")]
    NotInstalled(PkgName),
    #[error("no recipe for '{0}'")]
    NoRecipe(PkgName),
    #[error("building {name} failed ({why}). Last lines of {}:\n{tail}", log.display())]
    Build {
        name: PkgName,
        why: String,
        log: PathBuf,
        tail: String,
    },
    /// Installing a package would overwrite something. Nothing has been changed.
    #[error("{name} conflicts with files on the system:\n  {}", conflicts.join("\n  "))]
    Conflict {
        name: PkgName,
        conflicts: Vec<String>,
    },
    #[error("{0}")]
    Other(String),
}

impl Error {
    pub fn invalid(path: impl Into<PathBuf>, msg: impl ToString) -> Self {
        Error::Invalid {
            path: path.into(),
            msg: msg.to_string(),
        }
    }

    pub fn other(msg: impl Into<String>) -> Self {
        Error::Other(msg.into())
    }
}

/// Adds the path to an IO error. "No such file or directory" is useless without one.
pub trait IoContext<T> {
    /// `what` reads as a verb: "reading", "creating".
    fn at(self, what: &'static str, path: impl AsRef<Path>) -> Result<T>;
}

impl<T, E: Into<io::Error>> IoContext<T> for std::result::Result<T, E> {
    fn at(self, what: &'static str, path: impl AsRef<Path>) -> Result<T> {
        self.map_err(|e| Error::Io {
            what,
            path: path.as_ref().to_owned(),
            source: e.into(),
        })
    }
}
