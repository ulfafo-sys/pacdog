//! Small checked types. Holding one means the value has already been validated.

use std::borrow::Borrow;
use std::cmp::Ordering;
use std::fmt;
use std::path::{Component, Path, PathBuf};
use std::str::FromStr;

use serde::{Deserialize, Serialize};

use crate::version::vercmp;

/// Implements the string conversions serde and `Display` need, on top of `FromStr`.
macro_rules! string_type {
    ($t:ident) => {
        impl TryFrom<String> for $t {
            type Error = String;
            fn try_from(s: String) -> Result<Self, String> {
                s.parse()
            }
        }
        impl From<$t> for String {
            fn from(v: $t) -> String {
                v.to_string()
            }
        }
    };
}

/// A package (or virtual package) name.
#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(try_from = "String", into = "String")]
pub struct PkgName(String);

impl PkgName {
    pub fn as_str(&self) -> &str {
        &self.0
    }
}

impl FromStr for PkgName {
    type Err = String;
    fn from_str(s: &str) -> Result<Self, String> {
        let ok = |c: char| c.is_ascii_lowercase() || c.is_ascii_digit() || "+._-".contains(c);
        if s.is_empty() {
            return Err("a package name can't be empty".into());
        }
        // A leading dot is reserved for the database's temporary entries.
        if s.starts_with(['.', '-']) {
            return Err(format!("package name '{s}' can't start with '.' or '-'"));
        }
        if !s.chars().all(ok) {
            return Err(format!(
                "package name '{s}' may only contain a-z, 0-9, '+', '.', '_' and '-'"
            ));
        }
        Ok(PkgName(s.into()))
    }
}

impl fmt::Display for PkgName {
    fn fmt(&self, f: &mut fmt::Formatter) -> fmt::Result {
        f.pad(&self.0)
    }
}

impl Borrow<str> for PkgName {
    fn borrow(&self) -> &str {
        &self.0
    }
}

string_type!(PkgName);

/// An upstream version.
///
/// There is no `Ord` here on purpose: `1.0` and `1.00` are different strings but the same version,
/// so a derived `Eq` would disagree with it. Compare with [`vercmp`] or [`Evr::compare`].
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(try_from = "String", into = "String")]
pub struct Version(String);

impl Version {
    pub fn as_str(&self) -> &str {
        &self.0
    }
}

impl FromStr for Version {
    type Err = String;
    fn from_str(s: &str) -> Result<Self, String> {
        if s.is_empty() {
            return Err("a version can't be empty".into());
        }
        if let Some(c) = s
            .chars()
            .find(|c| !c.is_ascii_alphanumeric() && !"._+~".contains(*c))
        {
            // '-' and ':' separate the version from the release and the epoch.
            return Err(format!("version '{s}' can't contain '{c}'"));
        }
        Ok(Version(s.into()))
    }
}

impl fmt::Display for Version {
    fn fmt(&self, f: &mut fmt::Formatter) -> fmt::Result {
        f.pad(&self.0)
    }
}

string_type!(Version);

/// Epoch, version and release: what decides whether one package is newer than another.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Evr {
    pub epoch: u32,
    pub version: Version,
    pub release: u32,
}

impl Evr {
    pub fn compare(&self, other: &Evr) -> Ordering {
        self.epoch
            .cmp(&other.epoch)
            .then_with(|| vercmp(self.version.as_str(), other.version.as_str()))
            .then_with(|| self.release.cmp(&other.release))
    }
}

/// `epoch:version-release`, with the epoch left out when it's 0.
impl fmt::Display for Evr {
    fn fmt(&self, f: &mut fmt::Formatter) -> fmt::Result {
        if self.epoch != 0 {
            write!(f, "{}:", self.epoch)?;
        }
        write!(f, "{}-{}", self.version, self.release)
    }
}

#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(try_from = "String", into = "String")]
pub struct Sha256(pub [u8; 32]);

impl FromStr for Sha256 {
    type Err = String;
    fn from_str(s: &str) -> Result<Self, String> {
        let mut bytes = [0; 32];
        hex::decode_to_slice(s, &mut bytes)
            .map_err(|_| format!("'{s}' is not a sha256 (64 hex digits)"))?;
        Ok(Sha256(bytes))
    }
}

impl fmt::Display for Sha256 {
    fn fmt(&self, f: &mut fmt::Formatter) -> fmt::Result {
        f.write_str(&hex::encode(self.0))
    }
}

impl fmt::Debug for Sha256 {
    fn fmt(&self, f: &mut fmt::Formatter) -> fmt::Result {
        fmt::Display::fmt(self, f)
    }
}

string_type!(Sha256);

/// A path relative to the root, such as `usr/lib/libz.so`. Never absolute, never with `..`.
#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct RelPath(PathBuf);

impl RelPath {
    pub fn new(path: impl AsRef<Path>) -> Result<Self, String> {
        let path = path.as_ref();
        let mut out = PathBuf::new();
        for c in path.components() {
            match c {
                Component::Normal(c) => out.push(c),
                Component::CurDir => {}
                Component::RootDir | Component::Prefix(_) => {
                    return Err(format!("'{}' must be relative to the root", path.display()));
                }
                Component::ParentDir => {
                    return Err(format!("'{}' can't contain '..'", path.display()));
                }
            }
        }
        if out.as_os_str().is_empty() {
            return Err("a path can't be empty".into());
        }
        Ok(RelPath(out))
    }

    pub fn as_path(&self) -> &Path {
        &self.0
    }

    /// Every directory above this path, nearest first. Doesn't include the root itself.
    pub fn parents(&self) -> impl Iterator<Item = &Path> {
        self.0
            .ancestors()
            .skip(1)
            .filter(|p| !p.as_os_str().is_empty())
    }
}

impl AsRef<Path> for RelPath {
    fn as_ref(&self) -> &Path {
        &self.0
    }
}

impl Borrow<Path> for RelPath {
    fn borrow(&self) -> &Path {
        &self.0
    }
}

impl fmt::Display for RelPath {
    fn fmt(&self, f: &mut fmt::Formatter) -> fmt::Result {
        self.0.display().fmt(f)
    }
}

impl TryFrom<String> for RelPath {
    type Error = String;
    fn try_from(s: String) -> Result<Self, String> {
        RelPath::new(s)
    }
}

impl<'de> Deserialize<'de> for RelPath {
    fn deserialize<D: serde::Deserializer<'de>>(d: D) -> Result<Self, D::Error> {
        RelPath::new(String::deserialize(d)?).map_err(serde::de::Error::custom)
    }
}

impl Serialize for RelPath {
    fn serialize<S: serde::Serializer>(&self, s: S) -> Result<S::Ok, S::Error> {
        self.0.serialize(s)
    }
}

/// Why a package is installed.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Reason {
    Explicit,
    Dependency,
}

impl fmt::Display for Reason {
    fn fmt(&self, f: &mut fmt::Formatter) -> fmt::Result {
        f.write_str(match self {
            Reason::Explicit => "explicit",
            Reason::Dependency => "dependency",
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn names() {
        for good in ["zlib", "gtk+", "libstdc++", "python-3.14", "7zip", "a_b"] {
            assert!(good.parse::<PkgName>().is_ok(), "{good}");
        }
        for bad in ["", "Zlib", "a b", "a/b", ".hidden", "-S", "é"] {
            assert!(bad.parse::<PkgName>().is_err(), "{bad}");
        }
    }

    #[test]
    fn versions() {
        for good in ["1.3.1", "2024a", "1.0+git", "9.2.1025", "1.0~rc1"] {
            assert!(good.parse::<Version>().is_ok(), "{good}");
        }
        for bad in ["", "1.0-rc1", "1:2", "1 2", "1/2"] {
            assert!(bad.parse::<Version>().is_err(), "{bad}");
        }
    }

    #[test]
    fn rel_paths() {
        assert_eq!(
            RelPath::new("./usr//lib/").unwrap(),
            RelPath::new("usr/lib").unwrap()
        );
        for bad in ["/etc/passwd", "../x", "usr/../../x", "", "."] {
            assert!(RelPath::new(bad).is_err(), "{bad}");
        }
        let p = RelPath::new("usr/lib/libz.so").unwrap();
        let parents: Vec<_> = p.parents().collect();
        assert_eq!(parents, [Path::new("usr/lib"), Path::new("usr")]);
    }

    #[test]
    fn evr_order() {
        let evr = |epoch, v: &str, release| Evr {
            epoch,
            version: v.parse().unwrap(),
            release,
        };
        assert!(evr(0, "1.10", 1).compare(&evr(0, "1.9", 5)).is_gt());
        assert!(evr(0, "1.0", 2).compare(&evr(0, "1.0", 1)).is_gt());
        assert!(evr(1, "1.0", 1).compare(&evr(0, "2024.1", 1)).is_gt());
        assert_eq!(evr(0, "1.0", 1).to_string(), "1.0-1");
        assert_eq!(evr(2, "1.0", 1).to_string(), "2:1.0-1");
    }
}
