//! Puts a package's files on the system. This is where bugs destroy systems.
//!
//! It happens in two halves. First everything is written next to its final name, as
//! `path.pacdog-new`, and checked. If anything goes wrong there, it's undone and nothing has
//! changed. Then the new files are renamed into place, which is atomic for each file and safe for
//! programs that are running. A crash in this half is finished by the next run.

use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::ffi::OsString;
use std::fs::{self, File};
use std::io::{self, Write};
use std::os::unix::fs::{MetadataExt, PermissionsExt, lchown, symlink};
use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime};

use sha2::{Digest, Sha256 as Hasher};

use crate::archive::{Package, Payload};
use crate::check::hash_file;
use crate::error::{Error, IoContext, Result};
use crate::event::{Event, Events};
use crate::files::{FileEntry, FileKind, FileList, escape};
use crate::fsutil::remove_any;
use crate::glob;
use crate::journal::{Current, Journal};
use crate::meta::{Meta, now};
use crate::root::Root;
use crate::signals;
use crate::state::State;
use crate::types::{PkgName, Reason, RelPath, Sha256};

/// A package that has passed the conflict check, with a decision for each of its paths.
pub struct Checked<'a> {
    package: &'a Package,
    old: FileList,
    /// Final locations, with symlinks in parent directories followed.
    places: BTreeMap<RelPath, Place>,
}

struct Place {
    real: RelPath,
    action: Action,
}

#[derive(Clone, Copy, Debug, PartialEq)]
enum Action {
    /// The directory is already there.
    KeepDir,
    /// The directory is already there, but this package changes its mode or owner.
    AdjustDir,
    CreateDir,
    /// This package's old version had a file or symlink where there's a directory now.
    FileToDir,
    Replace,
    /// The user edited this config file and the package's version didn't change: leave it.
    KeepEdited,
    /// The user edited this config file and there's a new version: install it as `.pacnew`.
    Pacnew,
}

/// Finds out where every file goes and whether that would overwrite anything it shouldn't.
/// Changes nothing. `resuming` accepts files an interrupted run already put in place.
pub fn check<'a>(
    root: &Root,
    state: &State,
    package: &'a Package,
    overwrite: &[String],
    resuming: bool,
) -> Result<Checked<'a>> {
    let name = &package.info.name;
    let old = state.files(name)?;
    let old_real = real_paths(root, &old)?;
    let mut resolver = Resolver::new(root);
    let mut places = BTreeMap::new();
    let mut conflicts = Vec::new();

    for (path, entry) in &package.files.0 {
        let real = resolver.resolve(path)?;
        let full = root.path(&real);
        let found = match fs::symlink_metadata(&full) {
            _ if resolver.is_inside_fresh(path) => None,
            Ok(meta) => Some(meta),
            Err(e) if e.kind() == io::ErrorKind::NotFound => None,
            // A file where one of the parent directories should be. That parent reports it.
            Err(e) if e.kind() == io::ErrorKind::NotADirectory => None,
            Err(e) => return Err(e).at("checking", &full),
        };
        let was = old_real.get(&real).and_then(|p| old.0.get(p));
        let action = match found {
            None if entry.is_dir() => Action::CreateDir,
            None => Action::Replace,
            Some(found) if entry.is_dir() => {
                let old_dir = was.filter(|w| w.is_dir());
                // A directory entry may land on a symlink to a directory, like LFS's /lib.
                if full.is_dir() && was.is_none_or(FileEntry::is_dir) {
                    let changed = |w: &FileEntry| {
                        (w.mode, w.uid, w.gid) != (entry.mode, entry.uid, entry.gid)
                    };
                    if old_dir.is_some_and(changed) && !found.is_symlink() {
                        Action::AdjustDir
                    } else {
                        Action::KeepDir
                    }
                } else if was.is_some() && !found.is_dir() {
                    resolver.will_be_dir(path);
                    Action::FileToDir
                } else if resuming && found.is_dir() {
                    Action::KeepDir
                } else {
                    conflicts.push(format!("{path} is a directory in {name}, but not on disk"));
                    continue;
                }
            }
            Some(found) if found.is_dir() => {
                conflicts.push(format!("{path} is a directory on disk, but not in {name}"));
                continue;
            }
            Some(_) => {
                if let Some(owner) = state.other_owner(&real, name) {
                    conflicts.push(format!("{path} belongs to {owner}"));
                    continue;
                }
                let allowed = overwrite.iter().any(|g| glob::matches(g, path));
                let known = resuming || state.is_preserved(&real);
                if was.is_none() && !allowed && !known {
                    conflicts.push(format!("{path} exists, and no package owns it"));
                    continue;
                }
                let is_config = package.info.backup.contains(path);
                if is_config && was.is_none() {
                    adopt_action(&full, entry)?
                } else {
                    config_action(&full, entry, was.filter(|_| is_config))?
                }
            }
        };
        places.insert(path.clone(), Place { real, action });
    }
    if !conflicts.is_empty() {
        return Err(Error::Conflict {
            name: name.clone(),
            conflicts,
        });
    }
    Ok(Checked {
        package,
        old,
        places,
    })
}

/// Decides what to do with a config file that no package installed. Somebody wrote it, for example
/// `/etc/passwd` on a system that was built by hand, so it stays even with `--overwrite`.
fn adopt_action(full: &Path, new: &FileEntry) -> Result<Action> {
    let is_file = fs::symlink_metadata(full).is_ok_and(|m| m.is_file());
    let same = is_file && Some(hash_file(full)?) == new.sha256();
    Ok(if same {
        Action::Replace
    } else {
        Action::Pacnew
    })
}

/// Decides what to do with a file that exists. `was` is the old version of a config file.
fn config_action(full: &Path, new: &FileEntry, was: Option<&FileEntry>) -> Result<Action> {
    let (Some(old), Some(new)) = (was.and_then(FileEntry::sha256), new.sha256()) else {
        return Ok(Action::Replace);
    };
    // A symlink instead of the file is an edit too.
    let is_file = fs::symlink_metadata(full).is_ok_and(|m| m.is_file());
    let disk = if is_file {
        Some(hash_file(full)?)
    } else {
        None
    };
    Ok(if disk == Some(old) || disk == Some(new) {
        Action::Replace
    } else if old == new {
        Action::KeepEdited
    } else {
        Action::Pacnew
    })
}

/// Installs a checked package, replacing its old version if there is one. Returns every path that
/// was added, changed or deleted, for the hooks.
pub fn install(
    root: &Root,
    state: &mut State,
    checked: &Checked,
    reason: Reason,
    journal: &mut Journal,
    events: &mut Events,
) -> Result<BTreeSet<RelPath>> {
    let package = checked.package;
    let name = &package.info.name;
    let package_path = package.path.to_string_lossy().into_owned();
    let new_dirs = checked.reals(|a| a == Action::CreateDir);
    journal.current = Some(Current::Staging {
        name: name.clone(),
        package: package_path.clone(),
        new_dirs: new_dirs.map(|p| escape(p.as_path().as_os_str())).collect(),
    });
    journal.write(root)?;

    let mut staging = Staging {
        root,
        checked,
        can_chown: rustix::process::geteuid().is_root(),
        created: Vec::new(),
        aside: Vec::new(),
    };
    if let Err(e) = staging.write() {
        staging.undo();
        journal.current = None;
        journal.write(root)?;
        return Err(e);
    }
    failpoint("staged");

    // From here on an interruption would leave the system half changed.
    let _deferred = signals::defer();
    journal.current = Some(Current::Installing {
        name: name.clone(),
        package: package_path,
        reason,
    });
    journal.write(root)?;
    commit(root, checked, events)?;
    let mut touched: BTreeSet<RelPath> = package.files.0.keys().cloned().collect();
    touched.extend(delete_leftovers(root, state, checked, events)?);
    failpoint("before-db");

    let meta = Meta {
        pkg: package.info.clone(),
        reason,
        installed: now(),
    };
    state.record(meta, &package.files)?;
    journal.current = None;
    journal.write(root)?;
    Ok(touched)
}

impl Checked<'_> {
    /// Where everything except directories will end up.
    pub fn files(&self) -> impl Iterator<Item = &RelPath> {
        let is_file = |path: &RelPath| !self.package.files.0[path].is_dir();
        self.places
            .iter()
            .filter(move |(path, _)| is_file(path))
            .map(|(_, place)| &place.real)
    }

    fn reals(&self, want: impl Fn(Action) -> bool) -> impl Iterator<Item = &RelPath> {
        self.places
            .values()
            .filter(move |p| want(p.action))
            .map(|p| &p.real)
    }
}

/// The first half: everything written under temporary names.
struct Staging<'a> {
    root: &'a Root,
    checked: &'a Checked<'a>,
    can_chown: bool,
    created: Vec<PathBuf>,
    /// Files moved out of the way of a new directory: where they were, and where they are.
    aside: Vec<(PathBuf, PathBuf)>,
}

impl Staging<'_> {
    fn write(&mut self) -> Result<()> {
        // Sorted, so parents come before what's inside them.
        for place in self.checked.places.values() {
            let full = self.root.path(&place.real);
            match place.action {
                Action::FileToDir => {
                    let aside = with_suffix(&full, ".pacdog-old");
                    fs::rename(&full, &aside).at("moving", &full)?;
                    self.aside.push((full.clone(), aside));
                }
                Action::CreateDir => {}
                _ => continue,
            }
            // The root itself may not have the parents of the first package's directories.
            if let Some(parent) = full.parent() {
                fs::create_dir_all(parent).at("creating", parent)?;
            }
            match fs::create_dir(&full) {
                Err(e) if e.kind() == io::ErrorKind::AlreadyExists && full.is_dir() => continue,
                made => made.at("creating", &full)?,
            }
            self.created.push(full);
        }

        let mut devices: HashMap<u64, PathBuf> = HashMap::new();
        self.checked.package.unpack(|path, payload| {
            let place = &self.checked.places[path];
            let entry = &self.checked.package.files.0[path];
            let full = self.root.path(&place.real);
            let new = with_suffix(&full, ".pacdog-new");
            if !entry.is_dir() {
                remove_any(&new)?;
                let parent = full.parent().unwrap_or(self.root.base());
                fs::create_dir_all(parent).at("creating", parent)?;
                let meta = fs::metadata(parent).at("reading", parent)?;
                devices
                    .entry(meta.dev())
                    .or_insert_with(|| parent.to_owned());
            }
            match payload {
                Payload::Dir => return Ok(()),
                Payload::Symlink => {
                    let FileKind::Symlink(target) = &entry.kind else {
                        unreachable!("unpack checks that entries match the list");
                    };
                    symlink(target, &new).at("creating", &new)?;
                    if self.can_chown {
                        lchown(&new, Some(entry.uid), Some(entry.gid)).at("changing", &new)?;
                    }
                }
                Payload::Hardlink(first) => {
                    let first = self.root.path(&self.checked.places[&first].real);
                    let first = with_suffix(&first, ".pacdog-new");
                    // Not possible across filesystems, and a copy is just as good there.
                    if fs::hard_link(&first, &new).is_err() {
                        fs::copy(&first, &new).at("copying", &first)?;
                        self.set_attributes(&new, entry)?;
                    }
                }
                Payload::File { mtime, data } => {
                    let mut file = File::create_new(&new).at("creating", &new)?;
                    let hash = copy_and_hash(data, &mut file).at("writing", &new)?;
                    if Some(hash) != entry.sha256() {
                        return Err(Error::invalid(
                            &self.checked.package.path,
                            format!("the package is damaged: {path} doesn't match its checksum"),
                        ));
                    }
                    self.set_attributes(&new, entry)?;
                    let time = SystemTime::UNIX_EPOCH + Duration::from_secs(mtime);
                    file.set_modified(time).at("changing", &new)?;
                }
            }
            Ok(())
        })?;

        // Directories get their modes last: they might not be writable.
        for (path, place) in &self.checked.places {
            if matches!(place.action, Action::CreateDir | Action::FileToDir) {
                let entry = &self.checked.package.files.0[path];
                self.set_attributes(&self.root.path(&place.real), entry)?;
            }
        }

        // Once per filesystem instead of once per file. For thousands of small files, that's the
        // difference between seconds and minutes.
        for dir in devices.values() {
            let handle = File::open(dir).at("opening", dir)?;
            rustix::fs::syncfs(&handle).at("syncing", dir)?;
        }
        Ok(())
    }

    fn set_attributes(&self, path: &Path, entry: &FileEntry) -> Result<()> {
        // Owner first: changing it clears setuid.
        if self.can_chown {
            lchown(path, Some(entry.uid), Some(entry.gid)).at("changing the owner of", path)?;
        }
        fs::set_permissions(path, permissions(entry)).at("changing the mode of", path)
    }

    /// Puts everything back. Errors don't matter here: the one that got us here is the real one.
    fn undo(&self) {
        for place in self.checked.places.values() {
            let _ = fs::remove_file(with_suffix(&self.root.path(&place.real), ".pacdog-new"));
        }
        for dir in self.created.iter().rev() {
            let _ = fs::remove_dir(dir);
        }
        for (from, aside) in &self.aside {
            let _ = fs::rename(aside, from);
        }
    }
}

/// The second half: renames the new files into place.
fn commit(root: &Root, checked: &Checked, events: &mut Events) -> Result<()> {
    let mut first = true;
    for (path, place) in &checked.places {
        let full = root.path(&place.real);
        let new = with_suffix(&full, ".pacdog-new");
        match place.action {
            Action::Replace => fs::rename(&new, &full).at("replacing", &full)?,
            Action::KeepEdited => remove_any(&new)?,
            Action::Pacnew => {
                let pacnew = with_suffix(&full, ".pacnew");
                fs::rename(&new, &pacnew).at("creating", &pacnew)?;
                events(Event::Warning(format!(
                    "{} was edited, so the new version is in {}",
                    full.display(),
                    pacnew.display()
                )));
            }
            Action::AdjustDir => {
                let entry = &checked.package.files.0[path];
                if rustix::process::geteuid().is_root() {
                    lchown(&full, Some(entry.uid), Some(entry.gid)).at("changing", &full)?;
                }
                fs::set_permissions(&full, permissions(entry)).at("changing", &full)?;
            }
            Action::FileToDir => remove_any(&with_suffix(&full, ".pacdog-old"))?,
            Action::CreateDir | Action::KeepDir => {}
        }
        if std::mem::take(&mut first) {
            failpoint("mid-commit");
        }
    }
    Ok(())
}

/// Deletes what the old version had and the new one doesn't.
fn delete_leftovers(
    root: &Root,
    state: &mut State,
    checked: &Checked,
    events: &mut Events,
) -> Result<BTreeSet<RelPath>> {
    let kept: BTreeSet<&RelPath> = checked.places.values().map(|p| &p.real).collect();
    let mut gone = checked.old.clone();
    // Compare real paths: `lib/x` and `usr/lib/x` can be the same file.
    let mut resolver = Resolver::new(root);
    let mut real = Vec::new();
    for path in gone.0.keys() {
        if checked.places.contains_key(path) || kept.contains(&resolver.resolve(path)?) {
            real.push(path.clone());
        }
    }
    for path in real {
        gone.0.remove(&path);
    }
    let info = &checked.package.info;
    for path in state.preserve(info, &gone)? {
        events(Event::Note(format!(
            "keeping {path} until everything that uses it is rebuilt"
        )));
        gone.0.remove(&path);
    }
    let installed = state.installed.get(&info.name);
    let backup = installed.map(|m| m.pkg.backup.clone()).unwrap_or_default();
    delete_files(root, state, &info.name, &gone, &backup, events)?;
    Ok(gone.0.into_keys().collect())
}

/// Deletes `files`, which belong to `name`. Config files from `keep_edited` that the user changed
/// are renamed to `.pacsave`. Directories go only if they're empty and nobody else has them.
/// Things that are already gone are fine.
pub fn delete_files(
    root: &Root,
    state: &State,
    name: &PkgName,
    files: &FileList,
    keep_edited: &[RelPath],
    events: &mut Events,
) -> Result<()> {
    let mut resolver = Resolver::new(root);
    // Backwards, so what's inside a directory goes before the directory.
    for (path, entry) in files.0.iter().rev() {
        let real = resolver.resolve(path)?;
        let full = root.path(&real);
        // Never following symlinks here: on LFS /lib is one, and it's not ours to delete.
        let Ok(found) = fs::symlink_metadata(&full) else {
            continue;
        };
        if entry.is_dir() {
            if found.is_dir() && state.other_owner(path, name).is_none() {
                match fs::remove_dir(&full) {
                    Err(e) if e.kind() == io::ErrorKind::DirectoryNotEmpty => {}
                    // A mount point, such as /boot.
                    Err(e) if e.kind() == io::ErrorKind::ResourceBusy => {}
                    result => result.at("deleting", &full)?,
                }
            }
            continue;
        }
        if found.is_dir() {
            events(Event::Warning(format!(
                "{} is a directory now, leaving it alone",
                full.display()
            )));
            continue;
        }
        let edited = keep_edited.contains(path)
            && found.is_file()
            && Some(hash_file(&full)?) != entry.sha256();
        if edited {
            let save = with_suffix(&full, ".pacsave");
            fs::rename(&full, &save).at("renaming", &full)?;
            events(Event::Warning(format!(
                "{} saved as {}",
                full.display(),
                save.display()
            )));
        } else {
            fs::remove_file(&full).at("deleting", &full)?;
        }
    }
    Ok(())
}

/// Cleans up after a run that was interrupted before anything was replaced.
pub fn undo_staging(root: &Root, package: &Package, new_dirs: &[RelPath]) -> Result<()> {
    let mut resolver = Resolver::new(root);
    for (path, entry) in &package.files.0 {
        let full = root.path(&resolver.resolve(path)?);
        if entry.is_dir() {
            let aside = with_suffix(&full, ".pacdog-old");
            if aside.symlink_metadata().is_ok() {
                let _ = fs::remove_dir(&full);
                fs::rename(&aside, &full).at("restoring", &full)?;
            }
        } else {
            remove_any(&with_suffix(&full, ".pacdog-new"))?;
        }
    }
    for dir in new_dirs.iter().rev() {
        let _ = fs::remove_dir(root.path(dir));
    }
    Ok(())
}

/// `Root::resolve`, remembering directories, since packages have many files in each.
struct Resolver<'a> {
    root: &'a Root,
    dirs: HashMap<PathBuf, PathBuf>,
    /// Directories about to replace a symlink. What the symlink points to doesn't matter.
    fresh: BTreeSet<PathBuf>,
}

impl<'a> Resolver<'a> {
    fn new(root: &'a Root) -> Self {
        Resolver {
            root,
            dirs: HashMap::new(),
            fresh: BTreeSet::new(),
        }
    }

    fn resolve(&mut self, path: &RelPath) -> Result<RelPath> {
        let parent = self.dir(path.as_path().parent().unwrap_or(Path::new("")))?;
        let name = path.as_path().file_name().unwrap_or_default();
        RelPath::new(parent.join(name)).map_err(Error::Other)
    }

    fn dir(&mut self, dir: &Path) -> Result<PathBuf> {
        let (Some(parent), Some(name)) = (dir.parent(), dir.file_name()) else {
            return Ok(PathBuf::new());
        };
        if let Some(known) = self.dirs.get(dir) {
            return Ok(known.clone());
        }
        let mut real = self.dir(parent)?.join(name);
        if self.fresh.contains(parent) {
            self.fresh.insert(dir.to_owned());
        } else if !self.fresh.contains(dir) {
            // The last component isn't followed, so ask about something inside the directory.
            let inside = RelPath::new(real.join("x")).map_err(Error::Other)?;
            real = self.root.resolve(&inside)?.as_path().into();
            real.pop();
        }
        self.dirs.insert(dir.to_owned(), real.clone());
        Ok(real)
    }

    /// `path` will be a real directory, whatever is there now.
    fn will_be_dir(&mut self, path: &RelPath) {
        self.fresh.insert(path.as_path().to_owned());
    }

    fn is_inside_fresh(&self, path: &RelPath) -> bool {
        path.parents().any(|p| self.fresh.contains(p))
    }
}

/// Maps the real location of each path to the path as listed.
fn real_paths(root: &Root, files: &FileList) -> Result<HashMap<RelPath, RelPath>> {
    let mut resolver = Resolver::new(root);
    let mut map = HashMap::new();
    for path in files.0.keys() {
        map.insert(resolver.resolve(path)?, path.clone());
    }
    Ok(map)
}

/// Root can write to a read-only directory. Everyone else, in a root of their own, has to keep
/// write access to put files into it.
fn permissions(entry: &FileEntry) -> fs::Permissions {
    let writable = entry.is_dir() && !rustix::process::geteuid().is_root();
    fs::Permissions::from_mode(entry.mode | if writable { 0o200 } else { 0 })
}

fn with_suffix(path: &Path, suffix: &str) -> PathBuf {
    let mut name = OsString::from(path);
    name.push(suffix);
    name.into()
}

fn copy_and_hash(from: &mut dyn io::Read, to: &mut File) -> io::Result<Sha256> {
    let mut hasher = Hasher::new();
    let mut buffer = vec![0; 128 * 1024];
    loop {
        match from.read(&mut buffer)? {
            0 => return Ok(Sha256(hasher.finalize().into())),
            n => {
                hasher.update(&buffer[..n]);
                to.write_all(&buffer[..n])?;
            }
        }
    }
}

/// Lets tests crash pacdog at the worst moments. Release builds don't have it.
fn failpoint(_name: &str) {
    #[cfg(debug_assertions)]
    if std::env::var_os("PACDOG_CRASH_AT").is_some_and(|at| at == _name) {
        std::process::abort();
    }
}
