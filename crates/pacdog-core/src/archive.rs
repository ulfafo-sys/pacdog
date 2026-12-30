//! Binary packages: `zlib-1.3.1-1.pkg.tar.zst`. `.PKGINFO` and `.FILES` come first, so they can be
//! read without unpacking the rest.

use std::collections::BTreeMap;
use std::ffi::OsStr;
use std::fs::{self, File};
use std::io::{self, BufReader, BufWriter, Read, Write};
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::MetadataExt;
use std::path::{Path, PathBuf};

use tar::{EntryType, Header};

use crate::error::{Error, IoContext, Result};
use crate::files::{FileKind, FileList};
use crate::fsutil::create_dirs;
use crate::meta::PkgInfo;
use crate::types::{Evr, PkgName, RelPath};

const INFO: &str = ".PKGINFO";
const FILES: &str = ".FILES";
/// No metadata file is anywhere near this big, so anything larger isn't one of ours.
const METADATA_LIMIT: u64 = 256 << 20;

pub fn file_name(name: &PkgName, evr: &Evr) -> String {
    format!("{name}-{evr}.pkg.tar.zst")
}

/// A package file whose metadata has been read.
#[derive(Clone, Debug)]
pub struct Package {
    pub path: PathBuf,
    pub info: PkgInfo,
    pub files: FileList,
}

/// One entry of a package's contents.
pub enum Payload<'a> {
    Dir,
    Symlink,
    File {
        /// Seconds since 1970. Python checks its caches against this.
        mtime: u64,
        data: &'a mut dyn Read,
    },
    /// The same file as an earlier entry.
    Hardlink(RelPath),
}

/// Packs `staging` into `dir` and returns the path of the package.
pub fn create(dir: &Path, staging: &Path, info: &PkgInfo, files: &FileList) -> Result<PathBuf> {
    create_dirs(dir)?;
    let path = dir.join(file_name(&info.name, &info.evr()));
    let part = path.with_added_extension("part");
    let result = write(&part, staging, info, files);
    if let Err(e) = result {
        let _ = fs::remove_file(&part);
        return Err(e);
    }
    fs::rename(&part, &path).at("renaming", &part)?;
    Ok(path)
}

fn write(path: &Path, staging: &Path, info: &PkgInfo, files: &FileList) -> Result<()> {
    let file = File::create(path).at("creating", path)?;
    let mut zstd = zstd::Encoder::new(BufWriter::new(file), 9).at("compressing", path)?;
    let threads = std::thread::available_parallelism().map_or(1, |n| n.get().min(8));
    zstd.multithread(threads as u32).at("compressing", path)?;
    let mut tar = tar::Builder::new(zstd);

    for (name, text) in [(INFO, info.to_toml()?), (FILES, files.to_text())] {
        let mut header = Header::new_gnu();
        header.set_size(text.len() as u64);
        header.set_mode(0o644);
        tar.append_data(&mut header, name, text.as_bytes())
            .at("writing", path)?;
    }

    let mut inodes: BTreeMap<(u64, u64), &RelPath> = BTreeMap::new();
    for (rel, entry) in &files.0 {
        let full = staging.join(rel);
        let meta = fs::symlink_metadata(&full).at("reading", &full)?;
        let mut header = Header::new_gnu();
        header.set_uid(entry.uid.into());
        header.set_gid(entry.gid.into());
        header.set_mode(entry.mode);
        header.set_mtime(meta.mtime().max(0) as u64);
        header.set_size(0);
        match &entry.kind {
            FileKind::Dir => {
                header.set_entry_type(EntryType::Directory);
                tar.append_data(&mut header, rel, io::empty())
            }
            FileKind::Symlink(target) => {
                header.set_entry_type(EntryType::Symlink);
                tar.append_link(&mut header, rel, target)
            }
            FileKind::File(_) => {
                if meta.nlink() > 1
                    && let Some(first) = inodes.get(&(meta.dev(), meta.ino()))
                {
                    header.set_entry_type(EntryType::Link);
                    tar.append_link(&mut header, rel, first)
                } else {
                    inodes.insert((meta.dev(), meta.ino()), rel);
                    header.set_size(meta.len());
                    let file = File::open(&full).at("opening", &full)?;
                    tar.append_data(&mut header, rel, file)
                }
            }
        }
        .at("packing", &full)?;
    }

    let zstd = tar.into_inner().at("writing", path)?;
    let mut buffer = zstd.finish().at("writing", path)?;
    buffer.flush().at("writing", path)?;
    buffer.get_ref().sync_all().at("syncing", path)
}

impl Package {
    /// Reads a package's metadata, but not its contents.
    pub fn open(path: &Path) -> Result<Package> {
        let mut archive = open(path)?;
        let mut entries = archive.entries().at("reading", path)?;
        let mut next = |name: &str| -> Result<String> {
            let not_ours = || Error::invalid(path, "this isn't a pacdog package");
            let entry = entries.next().ok_or_else(not_ours)?;
            let entry = entry.map_err(|_| not_ours())?;
            if entry.path_bytes() != name.as_bytes() || entry.size() > METADATA_LIMIT {
                return Err(not_ours());
            }
            let mut text = String::new();
            entry
                .take(METADATA_LIMIT)
                .read_to_string(&mut text)
                .at("reading", path)?;
            Ok(text)
        };
        let info = toml::from_str(&next(INFO)?).map_err(|e| Error::invalid(path, e))?;
        let files = FileList::parse(&next(FILES)?).map_err(|e| Error::invalid(path, e))?;
        Ok(Package {
            path: path.to_owned(),
            info,
            files,
        })
    }

    /// Calls `each` for everything in the package. Entries that aren't in the file list, or that
    /// aren't what the list says, are errors, and so are listed files that never turn up.
    pub fn unpack(&self, mut each: impl FnMut(&RelPath, Payload) -> Result<()>) -> Result<()> {
        let bad = |msg: String| Error::invalid(&self.path, msg);
        let mut missing: std::collections::BTreeSet<&RelPath> = self.files.0.keys().collect();
        let mut archive = open(&self.path)?;
        for entry in archive.entries().at("reading", &self.path)?.skip(2) {
            let mut entry = entry.at("reading", &self.path)?;
            // RelPath refuses absolute paths and `..`.
            let to_rel = |bytes: &[u8]| RelPath::new(OsStr::from_bytes(bytes)).map_err(&bad);
            let path = to_rel(&entry.path_bytes())?;
            let Some(listed) = self.files.0.get(&path) else {
                return Err(bad(format!("{path} isn't in the package's file list")));
            };
            if !missing.remove(&path) {
                return Err(bad(format!("{path} is in the package twice")));
            }
            let mtime = entry.header().mtime().unwrap_or(0);
            let payload = match (entry.header().entry_type(), &listed.kind) {
                (EntryType::Directory, FileKind::Dir) => Payload::Dir,
                (EntryType::Symlink, FileKind::Symlink(target)) => {
                    let actual = entry.link_name_bytes().unwrap_or_default();
                    if *actual != *target.as_os_str().as_bytes() {
                        return Err(bad(format!("{path} points somewhere else than listed")));
                    }
                    Payload::Symlink
                }
                (EntryType::Regular, FileKind::File(_)) => Payload::File {
                    mtime,
                    data: &mut entry,
                },
                (EntryType::Link, FileKind::File(_)) => {
                    let first = to_rel(&entry.link_name_bytes().unwrap_or_default())?;
                    // It has to be an earlier entry of this package, with the same contents.
                    let known = !missing.contains(&first)
                        && self
                            .files
                            .0
                            .get(&first)
                            .is_some_and(|f| f.kind == listed.kind);
                    if !known {
                        return Err(bad(format!("{path} is a hardlink to an unknown file")));
                    }
                    Payload::Hardlink(first)
                }
                (kind, _) => {
                    return Err(bad(format!("{path} has an unexpected type ({kind:?})")));
                }
            };
            each(&path, payload)?;
        }
        match missing.first() {
            Some(path) => Err(bad(format!("{path} is listed but missing"))),
            None => Ok(()),
        }
    }
}

fn open(path: &Path) -> Result<tar::Archive<impl Read>> {
    let file = File::open(path).at("opening", path)?;
    let zstd = zstd::Decoder::new(BufReader::new(file)).at("decompressing", path)?;
    Ok(tar::Archive::new(zstd))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::check::hash_file;
    use crate::files::FileEntry;
    use crate::meta::tests::info;

    /// A staging directory with a file, a hardlink to it, a symlink and a very long name.
    fn sample() -> (tempfile::TempDir, FileList) {
        let tmp = tempfile::tempdir().unwrap();
        let dir = tmp.path().join("pkg");
        let long = format!("usr/{}/{}", "d".repeat(120), "f".repeat(200));
        fs::create_dir_all(dir.join(&long).parent().unwrap()).unwrap();
        fs::write(dir.join(&long), "long").unwrap();
        fs::write(dir.join("usr/a"), "contents").unwrap();
        fs::hard_link(dir.join("usr/a"), dir.join("usr/b")).unwrap();
        std::os::unix::fs::symlink("a", dir.join("usr/c")).unwrap();
        let entry = |kind| FileEntry {
            mode: if matches!(kind, FileKind::Symlink(_)) {
                0
            } else {
                0o644
            },
            kind,
            uid: 0,
            gid: 0,
        };
        let file = |p: &str| entry(FileKind::File(hash_file(&dir.join(p)).unwrap()));
        let list = [
            ("usr".to_owned(), entry(FileKind::Dir)),
            (format!("usr/{}", "d".repeat(120)), entry(FileKind::Dir)),
            ("usr/a".into(), file("usr/a")),
            ("usr/b".into(), file("usr/b")),
            ("usr/c".into(), entry(FileKind::Symlink("a".into()))),
            (long.clone(), file(&long)),
        ];
        let list = list.map(|(p, e)| (RelPath::new(p).unwrap(), e));
        (tmp, FileList(list.into()))
    }

    #[test]
    fn round_trip() {
        let (tmp, files) = sample();
        let mut pkg_info = info("x", "1.0");
        pkg_info.epoch = 1;
        let path = create(tmp.path(), &tmp.path().join("pkg"), &pkg_info, &files).unwrap();
        assert_eq!(path.file_name().unwrap(), "x-1:1.0-1.pkg.tar.zst");

        let package = Package::open(&path).unwrap();
        assert_eq!(package.info, pkg_info);
        assert_eq!(package.files, files);
        let (mut contents, mut links) = (Vec::new(), 0);
        package
            .unpack(|path, payload| {
                match payload {
                    Payload::File { data, .. } => {
                        let mut text = String::new();
                        data.read_to_string(&mut text).unwrap();
                        contents.push(text);
                    }
                    Payload::Hardlink(first) => {
                        assert_eq!(
                            (path.to_string(), first.to_string()),
                            ("usr/b".into(), "usr/a".into())
                        );
                        links += 1;
                    }
                    _ => {}
                }
                Ok(())
            })
            .unwrap();
        contents.sort();
        assert_eq!(
            (contents, links),
            (vec!["contents".into(), "long".to_owned()], 1)
        );
    }

    /// Packages made by hand to attack the extractor.
    #[test]
    fn hostile_packages() {
        let attack = |files: &str, add: &dyn Fn(&mut tar::Builder<Vec<u8>>)| -> String {
            let tmp = tempfile::tempdir().unwrap();
            let mut tar = tar::Builder::new(Vec::new());
            for (name, text) in [
                (INFO, info("x", "1").to_toml().unwrap()),
                (FILES, files.into()),
            ] {
                let mut header = Header::new_gnu();
                header.set_size(text.len() as u64);
                tar.append_data(&mut header, name, text.as_bytes()).unwrap();
            }
            add(&mut tar);
            let path = tmp.path().join("x.pkg.tar.zst");
            let data = zstd::encode_all(&tar.into_inner().unwrap()[..], 1).unwrap();
            fs::write(&path, data).unwrap();
            match Package::open(&path) {
                Ok(package) => package.unpack(|_, _| Ok(())).unwrap_err().to_string(),
                Err(e) => e.to_string(),
            }
        };
        // tar::Builder won't write such names, so set the raw bytes.
        let raw = |name: &'static str, kind: EntryType, link: &'static str| {
            move |tar: &mut tar::Builder<Vec<u8>>| {
                let mut header = Header::new_gnu();
                header.as_gnu_mut().unwrap().name[..name.len()].copy_from_slice(name.as_bytes());
                header.as_gnu_mut().unwrap().linkname[..link.len()]
                    .copy_from_slice(link.as_bytes());
                header.set_entry_type(kind);
                header.set_size(0);
                header.set_cksum();
                tar.append(&header, io::empty()).unwrap();
            }
        };
        let hash = "e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855";
        let listed = format!("f\t0644\t0:0\t{hash}\tusr/x\n");

        let err = attack("", &raw("../../etc/passwd", EntryType::Regular, ""));
        assert!(err.contains("can't contain '..'"), "{err}");
        let err = attack("", &raw("/etc/passwd", EntryType::Regular, ""));
        assert!(err.contains("must be relative"), "{err}");
        let err = attack("", &raw("usr/x", EntryType::Regular, ""));
        assert!(err.contains("isn't in the package's file list"), "{err}");
        let err = attack(&listed, &raw("usr/x", EntryType::Fifo, ""));
        assert!(err.contains("unexpected type"), "{err}");
        let err = attack(&listed, &raw("usr/x", EntryType::Link, "../../etc/shadow"));
        assert!(err.contains("can't contain '..'"), "{err}");
        let err = attack(&listed, &raw("usr/x", EntryType::Link, "etc/shadow"));
        assert!(err.contains("unknown file"), "{err}");
        let err = attack(&listed, &|_| {});
        assert!(err.contains("listed but missing"), "{err}");
        let err = attack(&listed.replace("usr/x", "../x"), &|_| {});
        assert!(err.contains("can't contain '..'"), "{err}");
    }
}
