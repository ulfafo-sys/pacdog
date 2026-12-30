//! Progress reports from long-running work.

use crate::types::{Evr, PkgName};

#[derive(Debug)]
pub enum Event<'a> {
    /// A download has started or moved on. `total` is unknown if the server doesn't say.
    Download {
        file: &'a str,
        done: u64,
        total: Option<u64>,
    },
    Downloaded {
        file: &'a str,
    },
    Building {
        name: &'a PkgName,
        evr: &'a Evr,
    },
    /// Raw output of a build script.
    Output(&'a [u8]),
    Packaged {
        name: &'a PkgName,
        path: &'a std::path::Path,
    },
    /// `from` is the version being replaced, if any.
    Installing {
        name: &'a PkgName,
        from: Option<&'a Evr>,
        to: &'a Evr,
    },
    Removing {
        name: &'a PkgName,
    },
    Hook {
        description: &'a str,
    },
    Note(String),
    Warning(String),
}

pub type Events<'a> = dyn FnMut(Event) + 'a;
