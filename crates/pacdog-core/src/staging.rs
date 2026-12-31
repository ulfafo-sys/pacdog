//! The staging directory a build installs into: cleaning it up, and checking that what's in there
//! is safe to put on an LFS system.

use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::os::unix::fs::{FileTypeExt, MetadataExt, PermissionsExt};
use std::path::{Path, PathBuf};

use crate::check::hash_file;
use crate::elf::{self, Object};
use crate::error::{Error, IoContext, Result};
use crate::files::{FileEntry, FileKind, FileList};
use crate::fsutil::remove_any;
use crate::recipe::{Allow, Recipe};
use crate::types::RelPath;

/// Directories packages may put things in.
const TOPLEVEL: [&str; 4] = ["usr", "etc", "var", "opt"];
/// On LFS these are symlinks into `usr`, and a package shipping them as directories would replace
/// the symlinks.
const MERGED: [&str; 4] = ["bin", "sbin", "lib", "lib64"];

#[derive(Debug, Default)]
pub struct Staged {
    pub paths: BTreeMap<RelPath, fs::Metadata>,
    pub objects: BTreeMap<RelPath, Object>,
}

impl Staged {
    /// Cleans the staging directory, then checks it. Reports every problem at once.
    pub fn check(dir: &Path, build_paths: &[&Path], recipe: &Recipe) -> Result<Staged> {
        let mut staged = Staged::default();
        walk(dir, dir, &mut staged.paths)?;
        staged.clean(dir, recipe)?;

        let mut problems = staged.layout_problems(recipe);
        for (path, meta) in &staged.paths {
            let kind = meta.file_type();
            if kind.is_fifo() || kind.is_socket() || kind.is_block_device() || kind.is_char_device()
            {
                problems.push(format!("{path} is a device, pipe or socket"));
            }
            // Setuid only ever comes from the recipe, where a reviewer can see it.
            let special = !kind.is_symlink() && meta.mode() & 0o6000 != 0;
            if special && !recipe.perms.contains_key(path) {
                problems.push(format!(
                    "{path} is setuid or setgid; if it should be, give it a mode in [perms]"
                ));
            }
            if kind.is_file()
                && let Some(object) = elf::scan(&dir.join(path))?
            {
                staged.objects.insert(path.clone(), object);
            }
        }
        for path in recipe.perms.keys() {
            if !staged.paths.contains_key(path) {
                problems.push(format!(
                    "[perms] names {path}, but the build didn't install it"
                ));
            }
        }
        if !recipe.lint.allow.contains(&Allow::Rpath) {
            for (path, object) in &staged.objects {
                let Object::Linked { rpaths, .. } = object else {
                    continue;
                };
                for rpath in rpaths {
                    if build_paths.iter().any(|b| Path::new(rpath).starts_with(b)) {
                        problems.push(format!("{path} looks for libraries in {rpath}"));
                    }
                }
            }
        }
        // Without sources there was nothing to build: such a package only pulls in others.
        let only_deps = recipe.sources.is_empty() && !recipe.deps.is_empty();
        if staged.paths.is_empty() && !only_deps {
            problems.push("the build installed nothing; does it use $PKGDIR?".into());
        }
        if problems.is_empty() {
            return Ok(staged);
        }
        Err(Error::other(format!(
            "{} can't be packaged:\n  {}",
            recipe.name,
            problems.join("\n  ")
        )))
    }

    /// Deletes things that never belong in a package.
    fn clean(&mut self, dir: &Path, recipe: &Recipe) -> Result<()> {
        let keep_la = recipe.lint.allow.contains(&Allow::LaFiles);
        let unwanted = |path: &RelPath| {
            // Every texinfo package has its own copy of the index. A hook rebuilds the real one.
            path.as_path() == "usr/share/info/dir"
                || (!keep_la && path.as_path().extension().is_some_and(|e| e == "la"))
        };
        let doomed: Vec<RelPath> = self
            .paths
            .iter()
            .filter(|(path, meta)| !meta.is_dir() && unwanted(path))
            .map(|(path, _)| path.clone())
            .collect();
        for path in doomed {
            remove_any(&dir.join(&path))?;
            self.paths.remove(&path);
        }
        Ok(())
    }

    fn layout_problems(&self, recipe: &Recipe) -> Vec<String> {
        let mut problems = Vec::new();
        for (path, meta) in &self.paths {
            if path.parents().next().is_some() {
                continue; // not at the top
            }
            let name = path.to_string();
            let allowed = recipe.lint.toplevel.contains(&name);
            if MERGED.contains(&name.as_str()) && !(allowed && meta.is_symlink()) {
                problems.push(format!(
                    "/{name} is a symlink on LFS; install into /usr/{name} instead"
                ));
            } else if !allowed && !TOPLEVEL.contains(&name.as_str()) {
                problems.push(format!(
                    "/{name} isn't a place for packages; if this one needs it, add it to [lint] toplevel"
                ));
            }
        }
        problems
    }

    /// The sonames this package has to offer, and the ones it needs from others.
    pub fn sonames(&self) -> (Vec<String>, Vec<String>) {
        let mut provided = BTreeSet::new();
        let mut all_needed = BTreeSet::new();
        for (path, object) in &self.objects {
            if let Object::Linked { soname, needed, .. } = object {
                provided.extend(soname.clone());
                all_needed.extend(needed.iter().cloned());
                // A library without a soname is found by its filename.
                let name = path.as_path().file_name().and_then(|n| n.to_str());
                if soname.is_none() && name.is_some_and(|n| n.contains(".so")) {
                    all_needed.remove(name.unwrap_or_default());
                }
            }
        }
        let needed = all_needed.difference(&provided).cloned().collect();
        (provided.into_iter().collect(), needed)
    }

    /// The final file list, with hashes and the owners and modes the installed files will have.
    pub fn file_list(&self, dir: &Path, recipe: &Recipe) -> Result<FileList> {
        let mut list = BTreeMap::new();
        for path in self.paths.keys() {
            let full = dir.join(path);
            // Stripping may have changed the file since the first look.
            let meta = fs::symlink_metadata(&full).at("reading", &full)?;
            let mut mode = meta.permissions().mode() & 0o7777;
            let kind = if meta.is_symlink() {
                mode = 0;
                FileKind::Symlink(fs::read_link(&full).at("reading link", &full)?)
            } else if meta.is_dir() {
                FileKind::Dir
            } else {
                FileKind::File(hash_file(&full)?)
            };
            let perm = recipe.perms.get(path);
            if let Some(m) = perm.and_then(|p| p.mode) {
                mode = m;
            }
            let entry = FileEntry {
                kind,
                mode,
                uid: perm.map_or(0, |p| p.owner),
                gid: perm.map_or(0, |p| p.group),
            };
            list.insert(path.clone(), entry);
        }
        Ok(FileList(list))
    }

    /// Bytes on disk. Call it after stripping.
    pub fn size(&self, dir: &Path) -> Result<u64> {
        let mut seen = BTreeSet::new();
        let mut total = 0;
        for (path, meta) in &self.paths {
            if meta.is_file() {
                let full = dir.join(path);
                let now = fs::symlink_metadata(&full).at("reading", &full)?;
                if seen.insert(now.ino()) {
                    total += now.len();
                }
            }
        }
        Ok(total)
    }

    /// Paths of files to strip: programs and shared libraries, then object files and static
    /// libraries. Hardlinks appear once.
    pub fn strippable(&self) -> (Vec<&RelPath>, Vec<&RelPath>) {
        let mut seen = BTreeSet::new();
        let (mut linked, mut unlinked) = (Vec::new(), Vec::new());
        for (path, object) in &self.objects {
            if !seen.insert(self.paths[path].ino()) {
                continue;
            }
            match object {
                Object::Linked { .. } => linked.push(path),
                Object::Unlinked => unlinked.push(path),
            }
        }
        (linked, unlinked)
    }
}

fn walk(base: &Path, dir: &Path, out: &mut BTreeMap<RelPath, fs::Metadata>) -> Result<()> {
    let entries: Vec<PathBuf> = fs::read_dir(dir)
        .and_then(|d| d.map(|e| e.map(|e| e.path())).collect())
        .at("reading", dir)?;
    for path in entries {
        // Not following symlinks: a build could point one at the real system.
        let meta = fs::symlink_metadata(&path).at("reading", &path)?;
        let is_dir = meta.is_dir();
        let relative = path.strip_prefix(base).unwrap_or(&path);
        let rel = RelPath::new(relative).map_err(|e| Error::invalid(&path, e))?;
        out.insert(rel, meta);
        if is_dir {
            walk(base, &path, out)?;
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::fs::symlink;

    struct Case {
        tmp: tempfile::TempDir,
        recipe: String,
    }

    impl Case {
        fn new(recipe: &str) -> Self {
            Case {
                tmp: tempfile::tempdir().unwrap(),
                recipe: format!("name='x'\nversion='1'\nsummary=''\n{recipe}"),
            }
        }
        fn file(self, path: &str, mode: u32) -> Self {
            let full = self.tmp.path().join(path);
            fs::create_dir_all(full.parent().unwrap()).unwrap();
            fs::write(&full, path).unwrap();
            fs::set_permissions(&full, fs::Permissions::from_mode(mode)).unwrap();
            self
        }
        fn link(self, target: &str, path: &str) -> Self {
            symlink(target, self.tmp.path().join(path)).unwrap();
            self
        }
        fn check(&self) -> Result<Staged, String> {
            let recipe = Recipe::parse(&self.recipe, Path::new("/r/x")).unwrap();
            Staged::check(self.tmp.path(), &[Path::new("/build")], &recipe)
                .map_err(|e| e.to_string())
        }
    }

    #[test]
    fn cleans_up() {
        let case = Case::new("")
            .file("usr/share/info/dir", 0o644)
            .file("usr/share/info/x.info", 0o644)
            .file("usr/lib/libx.la", 0o644);
        let staged = case.check().unwrap();
        let files: Vec<String> = staged.paths.keys().map(|p| p.to_string()).collect();
        assert_eq!(
            files,
            [
                "usr",
                "usr/lib",
                "usr/share",
                "usr/share/info",
                "usr/share/info/x.info"
            ]
        );
        let keep = Case::new("[lint]\nallow = ['la-files']").file("usr/lib/libx.la", 0o644);
        assert_eq!(keep.check().unwrap().paths.len(), 3);
    }

    #[test]
    fn layout() {
        let err = Case::new("")
            .file("lib/libx.so", 0o755)
            .check()
            .unwrap_err();
        assert!(err.contains("install into /usr/lib instead"), "{err}");
        let err = Case::new("").file("home/x", 0o644).check().unwrap_err();
        assert!(err.contains("/home isn't a place for packages"), "{err}");
        assert!(
            Case::new("")
                .check()
                .unwrap_err()
                .contains("installed nothing")
        );

        // The base layout package ships the symlinks themselves, and only as symlinks.
        let base = "[lint]\ntoplevel = ['lib', 'boot']";
        let ok = Case::new(base).file("boot/x", 0o644).link("usr/lib", "lib");
        assert!(ok.check().is_ok());
        assert!(Case::new(base).file("lib/x", 0o644).check().is_err());
    }

    #[test]
    fn setuid_has_to_be_declared() {
        let err = Case::new("")
            .file("usr/bin/su", 0o4755)
            .check()
            .unwrap_err();
        assert!(err.contains("usr/bin/su is setuid"), "{err}");

        let case = Case::new("[perms]\n'usr/bin/su' = { mode = '4755', group = 5 }")
            .file("usr/bin/su", 0o755);
        let recipe = Recipe::parse(&case.recipe, Path::new("/r/x")).unwrap();
        let list = case
            .check()
            .unwrap()
            .file_list(case.tmp.path(), &recipe)
            .unwrap();
        let su = &list.0[&RelPath::new("usr/bin/su").unwrap()];
        assert_eq!((su.mode, su.uid, su.gid), (0o4755, 0, 5));

        let err = Case::new("[perms]\n'usr/bin/gone' = {}")
            .file("usr/x", 0o644)
            .check();
        assert!(err.unwrap_err().contains("didn't install it"));
    }
}
