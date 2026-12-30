//! The `files` list: every path a package owns. One tab-separated line per entry, path last:
//!
//! ```text
//! d  0755  0:0  -            usr/include
//! f  0644  0:0  3b1f…e9      usr/include/zlib.h
//! l  -     0:0  libz.so.1.3  usr/lib/libz.so.1
//! ```
//!
//! The fields are type, mode, uid:gid, sha256 or link target, and path relative to the root.

use std::collections::BTreeMap;
use std::ffi::{OsStr, OsString};
use std::fmt::Write;
use std::os::unix::ffi::{OsStrExt, OsStringExt};
use std::path::PathBuf;

use crate::types::{RelPath, Sha256};

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum FileKind {
    File(Sha256),
    Dir,
    Symlink(PathBuf),
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct FileEntry {
    pub kind: FileKind,
    /// Permission bits, including setuid, setgid and sticky. Always 0 for symlinks.
    pub mode: u32,
    pub uid: u32,
    pub gid: u32,
}

impl FileEntry {
    pub fn is_dir(&self) -> bool {
        self.kind == FileKind::Dir
    }

    pub fn sha256(&self) -> Option<Sha256> {
        match self.kind {
            FileKind::File(h) => Some(h),
            _ => None,
        }
    }
}

/// Sorted by path, so a directory always comes before what's inside it.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct FileList(pub BTreeMap<RelPath, FileEntry>);

impl FileList {
    pub fn to_text(&self) -> String {
        let mut out = String::new();
        for (path, e) in &self.0 {
            let (kind, mode, data) = match &e.kind {
                FileKind::File(hash) => ('f', format!("{:04o}", e.mode), hash.to_string()),
                FileKind::Dir => ('d', format!("{:04o}", e.mode), "-".into()),
                FileKind::Symlink(target) => ('l', "-".into(), escape(target.as_os_str())),
            };
            let path = escape(path.as_path().as_os_str());
            // Writing to a String can't fail.
            let _ = writeln!(out, "{kind}\t{mode}\t{}:{}\t{data}\t{path}", e.uid, e.gid);
        }
        out
    }

    pub fn parse(text: &str) -> Result<Self, String> {
        let mut list = BTreeMap::new();
        for (i, line) in text.split_terminator('\n').enumerate() {
            let (path, entry) = parse_line(line).map_err(|e| format!("line {}: {e}", i + 1))?;
            list.insert(path, entry);
        }
        Ok(FileList(list))
    }
}

fn parse_line(line: &str) -> Result<(RelPath, FileEntry), String> {
    let fields: Vec<&str> = line.split('\t').collect();
    let &[kind, mode, owner, data, path] = &fields[..] else {
        return Err(format!("expected 5 fields, found {}", fields.len()));
    };
    let (uid, gid) = owner
        .split_once(':')
        .and_then(|(u, g)| Some((u.parse().ok()?, g.parse().ok()?)))
        .ok_or_else(|| format!("bad owner '{owner}'"))?;
    let octal = || match u32::from_str_radix(mode, 8) {
        Ok(m) if m <= 0o7777 => Ok(m),
        _ => Err(format!("bad mode '{mode}'")),
    };
    let (kind, mode) = match kind {
        "f" => (FileKind::File(data.parse()?), octal()?),
        "d" => (FileKind::Dir, octal()?),
        "l" => (FileKind::Symlink(unescape(data)?.into()), 0),
        _ => return Err(format!("unknown entry type '{kind}'")),
    };
    let entry = FileEntry {
        kind,
        mode,
        uid,
        gid,
    };
    Ok((RelPath::new(unescape(path)?)?, entry))
}

/// Linux paths are bytes: they can hold tabs, newlines and invalid UTF-8.
pub(crate) fn escape(s: &OsStr) -> String {
    let mut out = String::new();
    for chunk in s.as_bytes().utf8_chunks() {
        for c in chunk.valid().chars() {
            match c {
                '\\' => out.push_str("\\\\"),
                '\t' => out.push_str("\\t"),
                '\n' => out.push_str("\\n"),
                c => out.push(c),
            }
        }
        for b in chunk.invalid() {
            let _ = write!(out, "\\x{b:02x}");
        }
    }
    out
}

pub(crate) fn unescape(s: &str) -> Result<OsString, String> {
    let bad = || format!("bad escape in '{s}'");
    let mut out = Vec::with_capacity(s.len());
    let mut bytes = s.bytes();
    while let Some(b) = bytes.next() {
        if b != b'\\' {
            out.push(b);
            continue;
        }
        out.push(match bytes.next().ok_or_else(bad)? {
            b'\\' => b'\\',
            b't' => b'\t',
            b'n' => b'\n',
            b'x' => {
                let mut digit = || (bytes.next()? as char).to_digit(16);
                let (hi, lo) = (digit().ok_or_else(bad)?, digit().ok_or_else(bad)?);
                (hi * 16 + lo) as u8
            }
            _ => return Err(bad()),
        });
    }
    Ok(OsString::from_vec(out))
}

#[cfg(test)]
mod tests {
    use super::*;
    use proptest::prelude::*;

    #[test]
    fn format() {
        let text = "d\t0755\t0:0\t-\tusr/include\n\
                    f\t4755\t0:18\t38ef96b8dfe510d42707d9c781877914792541133e1870841463bfa73f883e32\tusr/bin/x\n\
                    l\t-\t0:0\tlibz.so.1.3.1\tusr/lib/libz.so.1\n";
        let list = FileList::parse(text).unwrap();
        let x = &list.0[&RelPath::new("usr/bin/x").unwrap()];
        assert_eq!((x.mode, x.uid, x.gid), (0o4755, 0, 18));
        // Written back sorted by path.
        assert_eq!(
            list.to_text()
                .lines()
                .next()
                .unwrap()
                .split('\t')
                .next_back(),
            Some("usr/bin/x")
        );
        assert_eq!(FileList::parse(&list.to_text()).unwrap(), list);
    }

    #[test]
    fn rejects_garbage() {
        for bad in [
            "x\t0755\t0:0\t-\tusr",
            "d\t0999\t0:0\t-\tusr",
            "d\t0755\t0\t-\tusr",
            "d\t0755\t0:0\t-\t/etc",
            "d\t0755\t0:0\t-\tusr/../../etc",
            "f\t0644\t0:0\tnothash\tusr/x",
            "d\t0755\tusr",
            "l\t-\t0:0\tbad\\q\tusr/x",
        ] {
            assert!(FileList::parse(bad).is_err(), "{bad}");
        }
    }

    proptest! {
        #[test]
        fn round_trips_any_name(name in prop::collection::vec(1u8..=255, 1..40),
                                target in prop::collection::vec(1u8..=255, 1..40)) {
            let name: Vec<u8> = name.into_iter().filter(|&b| b != b'/').collect();
            prop_assume!(!name.is_empty() && name != b"." && name != b"..");
            let path = RelPath::new(OsString::from_vec(name)).unwrap();
            let entry = FileEntry {
                kind: FileKind::Symlink(OsString::from_vec(target).into()),
                mode: 0, uid: 0, gid: 0,
            };
            let list = FileList([(path, entry)].into());
            let text = list.to_text();
            prop_assert_eq!(text.lines().count(), 1);
            prop_assert_eq!(FileList::parse(&text).unwrap(), list);
        }
    }
}
