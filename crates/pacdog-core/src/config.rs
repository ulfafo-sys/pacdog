//! `/etc/pacdog.toml`. Every setting has a default, so the file is optional.

use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::io;
use std::path::{Path, PathBuf};

use serde::Deserialize;

use crate::error::{Error, IoContext, Result};
use crate::recipe::Recipe;
use crate::types::PkgName;

#[derive(Clone, Debug, Deserialize)]
#[serde(deny_unknown_fields, default)]
pub struct Config {
    pub repo: RepoConfig,
    pub build: BuildConfig,
    /// Never upgraded by `-Su`, only when named.
    pub hold: BTreeSet<PkgName>,
    /// How many versions of each package `-Sc` leaves in the cache.
    pub keep: usize,
    /// Option defaults for every recipe that has them.
    pub options: BTreeMap<String, bool>,
    /// Settings for single packages.
    pub package: BTreeMap<PkgName, PackageConfig>,
    /// Which package to pick for a virtual name.
    pub prefer: BTreeMap<PkgName, PkgName>,
    pub i_love_daim: bool,
}

#[derive(Clone, Debug, Default, Deserialize)]
#[serde(deny_unknown_fields, default)]
pub struct RepoConfig {
    /// A git URL, or an https URL of a `.tar.gz` snapshot, which doesn't need git.
    pub url: Option<String>,
    pub branch: Option<String>,
    /// Use this directory as it is. `-Sy` leaves it alone.
    pub dir: Option<PathBuf>,
}

#[derive(Clone, Debug, Deserialize)]
#[serde(deny_unknown_fields, default)]
pub struct BuildConfig {
    /// The unprivileged user that runs builds when pacdog runs as root.
    pub user: String,
    /// The system builds see as `/`.
    pub root: Option<PathBuf>,
    /// Packages to treat as present even though pacdog didn't install them.
    pub provided: BTreeSet<PkgName>,
    pub jobs: Option<usize>,
    pub cflags: String,
    pub cxxflags: String,
    pub ldflags: String,
    pub strip: bool,
    pub sandbox: bool,
}

#[derive(Clone, Debug, Default, Deserialize)]
#[serde(deny_unknown_fields, default)]
pub struct PackageConfig {
    pub options: BTreeMap<String, bool>,
}

impl Default for Config {
    fn default() -> Self {
        let hold = ["glibc", "gcc", "binutils", "linux-api-headers"];
        Config {
            repo: RepoConfig::default(),
            build: BuildConfig::default(),
            hold: hold.iter().filter_map(|n| n.parse().ok()).collect(),
            keep: 3,
            options: BTreeMap::new(),
            package: BTreeMap::new(),
            prefer: BTreeMap::new(),
            i_love_daim: false,
        }
    }
}

impl Default for BuildConfig {
    fn default() -> Self {
        BuildConfig {
            user: "pacdog".into(),
            root: None,
            provided: BTreeSet::new(),
            jobs: None,
            cflags: "-O2 -pipe".into(),
            cxxflags: "-O2 -pipe".into(),
            ldflags: String::new(),
            strip: true,
            sandbox: true,
        }
    }
}

impl Config {
    /// Reads the config. A missing file gives the defaults, unless the user asked for it by name.
    pub fn load(path: &Path, required: bool) -> Result<Config> {
        match fs::read_to_string(path) {
            Ok(text) => toml::from_str(&text).map_err(|e| Error::invalid(path, e)),
            Err(e) if e.kind() == io::ErrorKind::NotFound && !required => Ok(Config::default()),
            Err(e) => Err(e).at("reading", path),
        }
    }

    /// The options to build `recipe` with: its defaults, then `[options]`, then
    /// `[package.<name>.options]`.
    pub fn options_for(&self, recipe: &Recipe) -> Result<BTreeMap<String, bool>> {
        let mut chosen: BTreeMap<String, bool> = recipe
            .options
            .iter()
            .map(|(name, def)| (name.clone(), def.default))
            .collect();
        for (name, value) in &self.options {
            if let Some(slot) = chosen.get_mut(name) {
                *slot = *value;
            }
        }
        if let Some(package) = self.package.get(&recipe.name) {
            for (name, value) in &package.options {
                match chosen.get_mut(name) {
                    Some(slot) => *slot = *value,
                    None => {
                        return Err(Error::other(format!(
                            "the config sets option '{name}' for {}, which has no such option",
                            recipe.name
                        )));
                    }
                }
            }
        }
        Ok(chosen)
    }

    pub fn jobs(&self) -> usize {
        self.build
            .jobs
            .or_else(|| std::thread::available_parallelism().ok().map(Into::into))
            .unwrap_or(1)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn options_layer() {
        let recipe = Recipe::parse(
            "name='x'\nversion='1'\nsummary=''\n[options.a]\n[options.b]\n[options.c]\ndefault=true",
            Path::new("/r/x"),
        )
        .unwrap();
        let config: Config = toml::from_str(
            "[options]\na = true\nb = true\nunrelated = true\n[package.x.options]\nb = false",
        )
        .unwrap();
        let want = [("a", true), ("b", false), ("c", true)].map(|(k, v)| (k.to_owned(), v));
        assert_eq!(config.options_for(&recipe).unwrap(), want.into());

        let typo: Config = toml::from_str("[package.x.options]\nd = false").unwrap();
        assert!(typo.options_for(&recipe).is_err());
    }

    #[test]
    fn typos_are_errors() {
        assert!(toml::from_str::<Config>("holds = []").is_err());
        assert!(Config::load(Path::new("/nope.toml"), false).is_ok());
        assert!(Config::load(Path::new("/nope.toml"), true).is_err());
    }
}
