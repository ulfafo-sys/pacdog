//! What pacdog knows about a package, apart from its files.

use std::collections::BTreeMap;

use serde::{Deserialize, Serialize};
use toml::value::Datetime;

use crate::error::{Error, Result};
use crate::recipe::TESTS_OPTION;
use crate::types::{Evr, PkgName, Reason, RelPath, Version};

/// Facts fixed when the package was built. Stored as `.PKGINFO` in the package.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct PkgInfo {
    pub name: PkgName,
    pub version: Version,
    pub release: u32,
    pub epoch: u32,
    pub summary: String,
    pub url: String,
    pub license: Vec<String>,
    /// Installed size in bytes.
    pub size: u64,
    pub built: Datetime,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub recipe_rev: Option<String>,
    pub deps: Vec<PkgName>,
    pub provides: Vec<PkgName>,
    pub conflicts: Vec<PkgName>,
    pub backup: Vec<RelPath>,
    pub sonames_provided: Vec<String>,
    pub sonames_needed: Vec<String>,
    /// Last, because TOML wants tables after plain values.
    pub options: BTreeMap<String, bool>,
}

impl PkgInfo {
    pub fn evr(&self) -> Evr {
        Evr {
            epoch: self.epoch,
            version: self.version.clone(),
            release: self.release,
        }
    }

    /// Whether the package goes by this name, directly or through `provides`.
    pub fn answers_to(&self, name: &PkgName) -> bool {
        self.name == *name || self.provides.contains(name)
    }

    /// Whether building with `options` would give a different package than this one.
    pub fn options_differ(&self, options: &BTreeMap<String, bool>) -> bool {
        let relevant = |o: &BTreeMap<String, bool>| {
            let mut o = o.clone();
            o.remove(TESTS_OPTION);
            o
        };
        relevant(&self.options) != relevant(options)
    }

    pub fn to_toml(&self) -> Result<String> {
        toml::to_string(self).map_err(|e| Error::other(format!("writing {}: {e}", self.name)))
    }
}

/// `meta.toml` in the local database: the package's facts plus those of its installation.
#[derive(Clone, Debug, PartialEq)]
pub struct Meta {
    pub pkg: PkgInfo,
    pub reason: Reason,
    pub installed: Datetime,
}

#[derive(Serialize, Deserialize)]
struct InstallFacts {
    reason: Reason,
    installed: Datetime,
}

impl Meta {
    pub fn to_toml(&self) -> Result<String> {
        let facts = InstallFacts {
            reason: self.reason,
            installed: self.installed,
        };
        let facts = toml::to_string(&facts).map_err(|e| Error::other(e.to_string()))?;
        Ok(facts + &self.pkg.to_toml()?)
    }

    pub fn parse(text: &str) -> Result<Meta, String> {
        let facts: InstallFacts = toml::from_str(text).map_err(|e| e.to_string())?;
        Ok(Meta {
            pkg: toml::from_str(text).map_err(|e| e.to_string())?,
            reason: facts.reason,
            installed: facts.installed,
        })
    }
}

/// The current time, to the second.
pub fn now() -> Datetime {
    let text = jiff::Timestamp::now()
        .strftime("%Y-%m-%dT%H:%M:%SZ")
        .to_string();
    text.parse()
        .expect("a formatted timestamp is a valid TOML datetime")
}

#[cfg(test)]
pub mod tests {
    use super::*;

    pub fn info(name: &str, version: &str) -> PkgInfo {
        PkgInfo {
            name: name.parse().unwrap(),
            version: version.parse().unwrap(),
            release: 1,
            epoch: 0,
            summary: String::new(),
            url: String::new(),
            license: vec![],
            size: 0,
            built: now(),
            recipe_rev: None,
            deps: vec![],
            provides: vec![],
            conflicts: vec![],
            backup: vec![],
            sonames_provided: vec![],
            sonames_needed: vec![],
            options: BTreeMap::new(),
        }
    }

    pub fn meta(name: &str, version: &str) -> Meta {
        Meta {
            pkg: info(name, version),
            reason: Reason::Explicit,
            installed: now(),
        }
    }

    #[test]
    fn round_trip() {
        let mut m = meta("zlib", "1.3.1");
        m.pkg.recipe_rev = Some("a1b2c3d".into());
        m.pkg.options.insert("static".into(), false);
        m.pkg.sonames_provided.push("libz.so.1".into());
        let text = m.to_toml().unwrap();
        assert!(
            text.starts_with("reason = \"explicit\"\ninstalled = 20"),
            "{text}"
        );
        assert_eq!(Meta::parse(&text).unwrap(), m);
    }

    #[test]
    fn tests_option_changes_nothing() {
        let mut p = info("x", "1");
        p.options = [("static".to_owned(), true), ("tests".to_owned(), false)].into();
        assert!(!p.options_differ(&[("static".into(), true), ("tests".into(), true)].into()));
        assert!(p.options_differ(&[("static".into(), false)].into()));
    }
}
