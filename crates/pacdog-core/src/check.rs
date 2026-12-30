//! Questions about installed packages: who needs whom, and are the files still what they were?

use std::fmt;
use std::fs::{self, File};
use std::io::{self, Read};
use std::os::unix::fs::{MetadataExt, PermissionsExt};
use std::path::Path;

use sha2::{Digest, Sha256 as Hasher};

use crate::db::Installed;
use crate::error::{IoContext, Result};
use crate::files::{FileKind, FileList};
use crate::meta::PkgInfo;
use crate::root::Root;
use crate::types::{PkgName, RelPath, Sha256};

/// Installed packages that need `pkg` and would have nothing else to turn to without it. That
/// covers declared dependencies and the libraries their programs link against.
pub fn required_by(pkg: &PkgInfo, installed: &Installed) -> Vec<PkgName> {
    let others = || {
        installed
            .values()
            .map(|m| &m.pkg)
            .filter(|p| p.name != pkg.name)
    };
    let needs_name =
        |dep: &PkgName| pkg.answers_to(dep) && !others().any(|other| other.answers_to(dep));
    let needs_library = |soname: &String| {
        pkg.sonames_provided.contains(soname)
            && !others().any(|other| other.sonames_provided.contains(soname))
    };
    others()
        .filter(|p| p.deps.iter().any(needs_name) || p.sonames_needed.iter().any(needs_library))
        .map(|p| p.name.clone())
        .collect()
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Problem {
    Missing,
    WrongType,
    Modified,
    /// A file listed in `backup` that the user changed. Not an error.
    EditedConfig,
    WrongTarget,
    WrongMode,
    WrongOwner,
}

impl fmt::Display for Problem {
    fn fmt(&self, f: &mut fmt::Formatter) -> fmt::Result {
        f.write_str(match self {
            Problem::Missing => "missing",
            Problem::WrongType => "is a different type of file",
            Problem::Modified => "modified",
            Problem::EditedConfig => "edited config file",
            Problem::WrongTarget => "points somewhere else",
            Problem::WrongMode => "wrong permissions",
            Problem::WrongOwner => "wrong owner",
        })
    }
}

/// Compares a package's files on disk with what was installed.
pub fn verify(root: &Root, pkg: &PkgInfo, files: &FileList) -> Result<Vec<(RelPath, Problem)>> {
    // Only root can give files away, so a root built by a normal user is owned by that user.
    let check_owner = rustix::process::geteuid().is_root();
    let mut problems = Vec::new();
    for (path, entry) in &files.0 {
        let full = root.path(path);
        let found = match fs::symlink_metadata(&full) {
            Ok(m) => m,
            Err(e) if e.kind() == io::ErrorKind::NotFound => {
                problems.push((path.clone(), Problem::Missing));
                continue;
            }
            Err(e) => return Err(e).at("checking", full),
        };
        let kind = found.file_type();
        let problem = match &entry.kind {
            // A directory entry may land on a symlink to a directory, as with LFS's /lib.
            FileKind::Dir if kind.is_symlink() && full.is_dir() => continue,
            FileKind::Dir if !kind.is_dir() => Some(Problem::WrongType),
            FileKind::File(_) if !kind.is_file() => Some(Problem::WrongType),
            FileKind::Symlink(_) if !kind.is_symlink() => Some(Problem::WrongType),
            FileKind::Symlink(target) => {
                let actual = fs::read_link(&full).at("reading link", &full)?;
                (actual != *target).then_some(Problem::WrongTarget)
            }
            FileKind::File(hash) if hash_file(&full)? != *hash => {
                Some(if pkg.backup.contains(path) {
                    Problem::EditedConfig
                } else {
                    Problem::Modified
                })
            }
            _ if found.permissions().mode() & 0o7777 != entry.mode => Some(Problem::WrongMode),
            _ => None,
        };
        let owner_differs = (found.uid(), found.gid()) != (entry.uid, entry.gid);
        let problem = problem.or((check_owner && owner_differs).then_some(Problem::WrongOwner));
        problems.extend(problem.map(|p| (path.clone(), p)));
    }
    Ok(problems)
}

pub fn hash_file(path: &Path) -> Result<Sha256> {
    let mut file = File::open(path).at("opening", path)?;
    hash_reader(&mut file).at("reading", path)
}

pub fn hash_reader(reader: &mut impl Read) -> io::Result<Sha256> {
    let mut hasher = Hasher::new();
    let mut buffer = vec![0; 128 * 1024];
    loop {
        match reader.read(&mut buffer)? {
            0 => return Ok(Sha256(hasher.finalize().into())),
            n => hasher.update(&buffer[..n]),
        }
    }
}
