//! The directory pacdog manages. Every path the program touches is built here, which is what makes
//! `--root` and tests in temp directories possible.

use std::collections::VecDeque;
use std::ffi::OsString;
use std::fs;
use std::io;
use std::path::{Component, Path, PathBuf};

use crate::error::{Error, IoContext, Result};
use crate::types::RelPath;

#[derive(Clone, Debug)]
pub struct Root {
    base: PathBuf,
    /// Where caches and builds go instead of `/var`, for building as a normal user.
    user_cache: Option<PathBuf>,
}

impl Root {
    pub fn new(base: impl AsRef<Path>) -> Result<Self> {
        let base = base.as_ref();
        let base = fs::canonicalize(base).at("opening root", base)?;
        if !base.is_dir() {
            return Err(Error::invalid(base, "the root has to be a directory"));
        }
        Ok(Root {
            base,
            user_cache: None,
        })
    }

    /// Puts sources, packages and build directories in `dir` instead of inside the root.
    pub fn with_user_cache(mut self, dir: PathBuf) -> Self {
        self.user_cache = Some(dir);
        self
    }

    pub fn base(&self) -> &Path {
        &self.base
    }

    /// True when this is the running system rather than a directory given with `--root`.
    pub fn is_system(&self) -> bool {
        self.base == Path::new("/")
    }

    pub fn path(&self, rel: &RelPath) -> PathBuf {
        self.base.join(rel)
    }

    pub fn config(&self) -> PathBuf {
        self.base.join("etc/pacdog.toml")
    }

    pub fn hooks(&self) -> PathBuf {
        self.base.join("etc/pacdog/hooks")
    }

    pub fn state(&self) -> PathBuf {
        self.base.join("var/lib/pacdog")
    }

    pub fn local_db(&self) -> PathBuf {
        self.state().join("local")
    }

    pub fn repo(&self) -> PathBuf {
        self.state().join("repos/main")
    }

    pub fn lock(&self) -> PathBuf {
        self.state().join("db.lck")
    }

    pub fn journal(&self) -> PathBuf {
        self.state().join("journal")
    }

    /// The list of old libraries that are still in use.
    pub fn preserved(&self) -> PathBuf {
        self.state().join("preserved")
    }

    pub fn sources(&self) -> PathBuf {
        self.cache().join("sources")
    }

    pub fn packages(&self) -> PathBuf {
        self.cache().join("packages")
    }

    /// What upstream's newest versions were when somebody last asked.
    pub fn versions(&self) -> PathBuf {
        self.cache().join("versions.json")
    }

    pub fn build(&self) -> PathBuf {
        match &self.user_cache {
            Some(dir) => dir.join("build"),
            None => self.base.join("var/tmp/pacdog/build"),
        }
    }

    fn cache(&self) -> PathBuf {
        match &self.user_cache {
            Some(dir) => dir.clone(),
            None => self.base.join("var/cache/pacdog"),
        }
    }

    /// Where `rel` really is, once symlinks in its parent directories are followed: `lib/libz.so`
    /// becomes `usr/lib/libz.so`. Absolute symlinks are taken relative to the root, so the result
    /// is always inside it. The last component is never followed.
    pub fn resolve(&self, rel: &RelPath) -> Result<RelPath> {
        let mut done: Vec<OsString> = Vec::new();
        let mut todo: VecDeque<OsString> = rel.as_path().iter().map(Into::into).collect();
        let mut links = 0;

        while let Some(name) = todo.pop_front() {
            if name == ".." {
                done.pop();
                continue;
            }
            done.push(name);
            if todo.is_empty() {
                break;
            }
            let here = self.base.join(done.iter().collect::<PathBuf>());
            let target = match fs::read_link(&here) {
                Ok(target) => target,
                // EINVAL: not a symlink.
                Err(e) if e.kind() == io::ErrorKind::InvalidInput => continue,
                Err(e) if e.kind() == io::ErrorKind::NotFound => continue,
                Err(e) if e.kind() == io::ErrorKind::NotADirectory => continue,
                Err(e) => return Err(e).at("reading link", here),
            };
            links += 1;
            if links > 40 {
                return Err(Error::invalid(here, "too many levels of symlinks"));
            }
            done.pop();
            if target.is_absolute() {
                done.clear();
            }
            for c in target.components().rev() {
                match c {
                    Component::Normal(c) => todo.push_front(c.into()),
                    Component::ParentDir => todo.push_front("..".into()),
                    _ => {}
                }
            }
        }
        RelPath::new(done.iter().collect::<PathBuf>())
            .map_err(|e| Error::invalid(self.path(rel), e))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::fs::symlink;

    #[test]
    fn resolve_stays_inside() {
        let tmp = tempfile::tempdir().unwrap();
        let root = Root::new(tmp.path()).unwrap();
        fs::create_dir_all(tmp.path().join("usr/lib")).unwrap();
        symlink("usr/lib", tmp.path().join("lib")).unwrap();
        symlink("/usr/lib", tmp.path().join("abs")).unwrap();
        symlink("../../../../../../etc", tmp.path().join("usr/escape")).unwrap();
        symlink("loop", tmp.path().join("loop")).unwrap();

        let resolve = |p: &str| {
            root.resolve(&RelPath::new(p).unwrap())
                .map(|p| p.to_string())
        };
        assert_eq!(resolve("lib/libz.so").unwrap(), "usr/lib/libz.so");
        assert_eq!(resolve("abs/libz.so").unwrap(), "usr/lib/libz.so");
        assert_eq!(resolve("usr/escape/passwd").unwrap(), "etc/passwd");
        assert_eq!(resolve("not/there/yet").unwrap(), "not/there/yet");
        assert_eq!(resolve("lib").unwrap(), "lib"); // the last component isn't followed
        assert!(resolve("loop/x").is_err());
    }
}
