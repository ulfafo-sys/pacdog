//! `pkg.toml` → [`Recipe`]. Parsing is strict, so the rest of the code can trust what it gets.

use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::path::{Path, PathBuf};

use serde::Deserialize;

use crate::crates;
use crate::error::{Error, IoContext, Result};
use crate::gomods;
use crate::types::{Evr, PkgName, RelPath, Sha256, Version};

/// The option that runs `./check`. It doesn't change what gets built.
pub const TESTS_OPTION: &str = "tests";

#[derive(Clone, Debug)]
pub struct Recipe {
    /// The directory holding `pkg.toml` and `build`.
    pub dir: PathBuf,
    pub name: PkgName,
    pub version: Version,
    pub release: u32,
    pub epoch: u32,
    pub summary: String,
    pub url: String,
    pub license: Vec<String>,
    pub deps: Vec<PkgName>,
    pub makedeps: Vec<PkgName>,
    pub checkdeps: Vec<PkgName>,
    pub provides: Vec<PkgName>,
    pub conflicts: Vec<PkgName>,
    pub backup: Vec<RelPath>,
    /// Includes the crates from `crates` and the modules from `modules`, which come last.
    pub sources: Vec<Source>,
    /// The `Cargo.lock` that lists them, relative to the recipe directory.
    pub crates: Option<RelPath>,
    /// The list of Go modules, relative to the recipe directory.
    pub modules: Option<RelPath>,
    pub options: BTreeMap<String, OptionDef>,
    pub perms: BTreeMap<RelPath, Perm>,
    pub strip: bool,
    pub lint: Lint,
    pub update: Option<Update>,
}

#[derive(Clone, Debug, PartialEq)]
pub struct Source {
    pub origin: Origin,
    /// What the file is called in `src/`.
    pub filename: String,
    pub sha256: Sha256,
    /// URL of a detached PGP signature.
    pub sig: Option<String>,
    pub extract: bool,
    /// Something for cargo or go to find, which doesn't go to `src/` itself.
    pub vendored: Option<Vendored>,
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub enum Vendored {
    /// A Rust crate, for `src/vendor`.
    Crate,
    /// A part of a Go module, for `src/modules`.
    Module,
}

#[derive(Clone, Debug, PartialEq)]
pub enum Origin {
    Url(String),
    /// Relative to the recipe directory.
    File(RelPath),
}

#[derive(Clone, Debug, Default, Deserialize)]
#[serde(deny_unknown_fields, default)]
pub struct OptionDef {
    pub default: bool,
    pub help: String,
    pub deps: Vec<PkgName>,
    pub makedeps: Vec<PkgName>,
}

/// Owner and mode for one path, applied when packaging. This is the only way to get a setuid
/// file into a package, because nothing in a build runs as root.
#[derive(Clone, Debug, PartialEq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Perm {
    #[serde(default, deserialize_with = "octal")]
    pub mode: Option<u32>,
    #[serde(default)]
    pub owner: u32,
    #[serde(default)]
    pub group: u32,
}

/// Exceptions from the checks that run after a build.
#[derive(Clone, Debug, Default, Deserialize)]
#[serde(deny_unknown_fields, default)]
pub struct Lint {
    /// Extra top-level paths the package may ship, such as `boot`.
    pub toplevel: Vec<String>,
    pub allow: BTreeSet<Allow>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum Allow {
    /// Keep libtool `.la` files.
    LaFiles,
    /// Let an RPATH point into the build directory.
    Rpath,
}

/// Where the update bot looks for new versions.
#[derive(Clone, Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Update {
    pub source: UpdateSource,
    pub repo: Option<String>,
    pub package: Option<String>,
    pub url: Option<String>,
    pub regex: Option<String>,
    pub host: Option<String>,
    /// Stripped from the front of a tag, like the `v` in `v1.2`.
    pub prefix: Option<String>,
    /// Rewrites tags that don't look like versions: `R_(\d+)_(\d+)_(\d+)` to `\1.\2.\3`.
    pub from_pattern: Option<String>,
    pub to_pattern: Option<String>,
    /// Skip versions that contain any of these.
    #[serde(default)]
    pub ignore: Vec<String>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum UpdateSource {
    Github,
    Gitlab,
    Git,
    Regex,
    Pypi,
    Crates,
    GnuFtp,
}

impl Update {
    fn check(&self) -> Result<(), String> {
        use UpdateSource::*;
        let need = |field: &Option<String>, name: &str| match field {
            Some(_) => Ok(()),
            None => Err(format!("[update] needs '{name}' for this source")),
        };
        match self.source {
            Github | Gitlab => need(&self.repo, "repo")?,
            Git => need(&self.url, "url")?,
            Regex => {
                need(&self.url, "url")?;
                need(&self.regex, "regex")?;
            }
            Pypi | Crates | GnuFtp => need(&self.package, "package")?,
        }
        if self.from_pattern.is_some() != self.to_pattern.is_some() {
            return Err("[update] needs both 'from_pattern' and 'to_pattern', or neither".into());
        }
        Ok(())
    }
}

/// `pkg.toml` exactly as written.
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Raw {
    name: PkgName,
    version: Version,
    #[serde(default = "one")]
    release: u32,
    #[serde(default)]
    epoch: u32,
    summary: String,
    #[serde(default)]
    url: String,
    #[serde(default)]
    license: Vec<String>,
    #[serde(default)]
    deps: Vec<PkgName>,
    #[serde(default)]
    makedeps: Vec<PkgName>,
    #[serde(default)]
    checkdeps: Vec<PkgName>,
    #[serde(default)]
    provides: Vec<PkgName>,
    #[serde(default)]
    conflicts: Vec<PkgName>,
    #[serde(default)]
    backup: Vec<RelPath>,
    #[serde(default)]
    source: Vec<RawSource>,
    crates: Option<RelPath>,
    modules: Option<RelPath>,
    #[serde(default)]
    options: BTreeMap<String, OptionDef>,
    #[serde(default)]
    perms: BTreeMap<RelPath, Perm>,
    #[serde(default = "yes")]
    strip: bool,
    #[serde(default)]
    lint: Lint,
    update: Option<Update>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct RawSource {
    url: Option<String>,
    file: Option<RelPath>,
    /// Overrides the filename taken from the URL.
    name: Option<String>,
    sha256: Sha256,
    sig: Option<String>,
    extract: Option<bool>,
}

fn one() -> u32 {
    1
}

fn yes() -> bool {
    true
}

fn octal<'de, D: serde::Deserializer<'de>>(d: D) -> Result<Option<u32>, D::Error> {
    let s = String::deserialize(d)?;
    match u32::from_str_radix(&s, 8) {
        Ok(m) if m <= 0o7777 => Ok(Some(m)),
        _ => Err(serde::de::Error::custom(format!("bad mode '{s}'"))),
    }
}

impl Recipe {
    /// Reads the recipe in `dir`, whose name has to match the package name.
    pub fn load(dir: &Path) -> Result<Recipe> {
        let path = dir.join("pkg.toml");
        let text = fs::read_to_string(&path).at("reading", &path)?;
        let recipe = Recipe::parse(&text, dir).map_err(|e| Error::invalid(&path, e))?;
        if !dir.join("build").is_file() {
            return Err(Error::invalid(dir, "the recipe has no 'build' script"));
        }
        for source in &recipe.sources {
            if source.sig.is_some() && recipe.keys()?.is_empty() {
                let msg = "a source has 'sig', but there is no keys/*.asc to check it with";
                return Err(Error::invalid(&path, msg));
            }
        }
        Ok(recipe)
    }

    pub fn parse(text: &str, dir: &Path) -> Result<Recipe, String> {
        let raw: Raw = toml::from_str(text).map_err(|e| e.to_string())?;
        if dir.file_name() != Some(raw.name.as_str().as_ref()) {
            return Err(format!(
                "the name '{}' doesn't match the directory it's in",
                raw.name
            ));
        }

        let mut sources = Vec::new();
        for s in raw.source {
            sources.push(source(s, &raw.version)?);
        }
        if let Some(lock) = &raw.crates {
            sources.extend(crates::read(&dir.join(lock))?);
        }
        if let Some(list) = &raw.modules {
            sources.extend(gomods::read(&dir.join(list))?);
        }
        let mut names = BTreeSet::new();
        if let Some(dup) = sources.iter().find(|s| !names.insert(&s.filename)) {
            return Err(format!(
                "two sources are called '{}'; set 'name' on one of them",
                dup.filename
            ));
        }

        for option in raw.options.keys() {
            let ok = |c: char| c.is_ascii_lowercase() || c.is_ascii_digit() || "_-".contains(c);
            if option.is_empty() || !option.chars().all(ok) {
                return Err(format!(
                    "option name '{option}' may only contain a-z, 0-9, '_' and '-'"
                ));
            }
        }
        if let Some(update) = &raw.update {
            update.check()?;
        }

        Ok(Recipe {
            dir: dir.to_owned(),
            name: raw.name,
            version: raw.version,
            release: raw.release,
            epoch: raw.epoch,
            summary: raw.summary,
            url: raw.url,
            license: raw.license,
            deps: raw.deps,
            makedeps: raw.makedeps,
            checkdeps: raw.checkdeps,
            provides: raw.provides,
            conflicts: raw.conflicts,
            backup: raw.backup,
            sources,
            crates: raw.crates,
            modules: raw.modules,
            options: raw.options,
            perms: raw.perms,
            strip: raw.strip,
            lint: raw.lint,
            update: raw.update,
        })
    }

    pub fn evr(&self) -> Evr {
        Evr {
            epoch: self.epoch,
            version: self.version.clone(),
            release: self.release,
        }
    }

    /// Whether `./check` should run with these options.
    pub fn runs_tests(&self, options: &BTreeMap<String, bool>) -> bool {
        options.get(TESTS_OPTION) == Some(&true) && self.dir.join("check").is_file()
    }

    /// What has to be installed for the package to work.
    pub fn runtime_deps(&self, options: &BTreeMap<String, bool>) -> BTreeSet<PkgName> {
        let from_options = self.enabled(options).flat_map(|o| &o.deps);
        self.deps.iter().chain(from_options).cloned().collect()
    }

    /// What has to be installed only while building.
    pub fn build_deps(&self, options: &BTreeMap<String, bool>) -> BTreeSet<PkgName> {
        let from_options = self.enabled(options).flat_map(|o| &o.makedeps);
        let check: &[PkgName] = if self.runs_tests(options) {
            &self.checkdeps
        } else {
            &[]
        };
        self.makedeps
            .iter()
            .chain(from_options)
            .chain(check)
            .cloned()
            .collect()
    }

    fn enabled(&self, chosen: &BTreeMap<String, bool>) -> impl Iterator<Item = &OptionDef> {
        self.options
            .iter()
            .filter(|(name, _)| chosen.get(*name) == Some(&true))
            .map(|(_, def)| def)
    }

    /// The upstream PGP keys shipped with the recipe.
    pub fn keys(&self) -> Result<Vec<PathBuf>> {
        let dir = self.dir.join("keys");
        if !dir.is_dir() {
            return Ok(Vec::new());
        }
        let mut keys = Vec::new();
        for entry in fs::read_dir(&dir).at("reading", &dir)? {
            let path = entry.at("reading", &dir)?.path();
            if path.extension().is_some_and(|e| e == "asc") {
                keys.push(path);
            }
        }
        keys.sort();
        Ok(keys)
    }
}

fn source(raw: RawSource, version: &Version) -> Result<Source, String> {
    let origin = match (raw.url, raw.file) {
        (Some(url), None) => {
            let url = expand(&url, version)?;
            if !url.starts_with("https://") && !url.starts_with("http://") {
                return Err(format!("source '{url}' has to be an http(s) URL"));
            }
            Origin::Url(url)
        }
        (None, Some(file)) => Origin::File(file),
        _ => return Err("a [[source]] needs either 'url' or 'file'".into()),
    };
    let filename = match (raw.name, &origin) {
        (Some(name), _) => expand(&name, version)?,
        (None, Origin::Url(url)) => url_filename(url).to_owned(),
        (None, Origin::File(file)) => file
            .as_path()
            .file_name()
            .and_then(|n| n.to_str())
            .unwrap_or_default()
            .to_owned(),
    };
    if filename.is_empty() || filename.starts_with(['.', '-']) || filename.contains(['/', '\0']) {
        return Err(format!(
            "can't use '{filename}' as a source filename; set 'name'"
        ));
    }
    Ok(Source {
        extract: raw.extract.unwrap_or_else(|| is_tarball(&filename)),
        sig: raw.sig.map(|s| expand(&s, version)).transpose()?,
        sha256: raw.sha256,
        origin,
        filename,
        vendored: None,
    })
}

/// The last path segment of a URL, without the query.
pub fn url_filename(url: &str) -> &str {
    let path = url.split(['?', '#']).next().unwrap_or(url);
    path.rsplit('/').next().unwrap_or(path)
}

fn is_tarball(name: &str) -> bool {
    let name = name.to_ascii_lowercase();
    name.contains(".tar.")
        || [".tar", ".tgz", ".tbz2", ".txz"]
            .iter()
            .any(|e| name.ends_with(e))
}

/// Fills in the placeholders a URL can use, shown here for version 2.8.3:
/// `{version}` 2.8.3, `{version_}` 2_8_3, `{major}` 2, `{major_minor}` 2.8.
pub fn expand(template: &str, version: &Version) -> Result<String, String> {
    let v = version.as_str();
    let mut out = String::new();
    let mut rest = template;
    while let Some(start) = rest.find('{') {
        let end = rest[start..]
            .find('}')
            .ok_or_else(|| format!("unclosed '{{' in '{template}'"))?;
        out.push_str(&rest[..start]);
        match &rest[start + 1..start + end] {
            "version" => out.push_str(v),
            "version_" => out.push_str(&v.replace('.', "_")),
            "major" => out.push_str(v.split('.').next().unwrap_or(v)),
            "major_minor" => {
                let parts: Vec<&str> = v.splitn(3, '.').take(2).collect();
                out.push_str(&parts.join("."));
            }
            other => return Err(format!("unknown placeholder '{{{other}}}' in '{template}'")),
        }
        rest = &rest[start + end + 1..];
    }
    out.push_str(rest);
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    const HASH: &str = "38ef96b8dfe510d42707d9c781877914792541133e1870841463bfa73f883e32";

    fn parse(extra: &str) -> Result<Recipe, String> {
        let text = format!("name = 'zlib'\nversion = '1.3.1'\nsummary = 'x'\n{extra}");
        Recipe::parse(&text, Path::new("/recipes/zlib"))
    }

    #[test]
    fn full_recipe() {
        let r = parse(&format!(
            r#"
            release = 2
            license = ["Zlib"]
            deps = ["a"]
            makedeps = ["cmake"]
            backup = ["etc/foo.conf"]
            [[source]]
            url = "https://zlib.net/zlib-{{version}}.tar.xz"
            sha256 = "{HASH}"
            [[source]]
            file = "patches/fix.patch"
            sha256 = "{HASH}"
            [options.static]
            default = false
            help = "Also install libz.a"
            [options.ssl]
            default = true
            deps = ["openssl"]
            [perms]
            "usr/bin/passwd" = {{ mode = "4755", group = 18 }}
            [update]
            source = "github"
            repo = "madler/zlib"
            ignore = ["rc", "beta"]
            "#
        ))
        .unwrap();
        assert_eq!(r.evr().to_string(), "1.3.1-2");
        assert_eq!(r.sources[0].filename, "zlib-1.3.1.tar.xz");
        assert!(r.sources[0].extract);
        assert!(!r.sources[1].extract);
        let perm = &r.perms[&RelPath::new("usr/bin/passwd").unwrap()];
        assert_eq!((perm.mode, perm.owner, perm.group), (Some(0o4755), 0, 18));

        let names =
            |set: BTreeSet<PkgName>| -> Vec<String> { set.into_iter().map(String::from).collect() };
        let on = BTreeMap::from([("ssl".into(), true), ("static".into(), false)]);
        let off = BTreeMap::from([("ssl".into(), false)]);
        assert_eq!(names(r.runtime_deps(&on)), ["a", "openssl"]);
        assert_eq!(names(r.runtime_deps(&off)), ["a"]);
        assert_eq!(names(r.build_deps(&on)), ["cmake"]);
    }

    #[test]
    fn each_rule_is_enforced() {
        let url = "https://x.org/a.tar.xz";
        for (bad, why) in [
            ("makedepends = ['cmake']".into(), "unknown field"),
            ("deps = ['Bad Name']".into(), "may only contain"),
            (format!("[[source]]\nurl = '{url}'"), "sha256"),
            (
                format!("[[source]]\nurl = '{url}'\nsha256 = 'SKIP'"),
                "not a sha256",
            ),
            (
                format!("[[source]]\nsha256 = '{HASH}'"),
                "either 'url' or 'file'",
            ),
            (
                format!("[[source]]\nfile = '../x'\nsha256 = '{HASH}'"),
                "'..'",
            ),
            (
                format!("[[source]]\nurl = 'ftp://x/a'\nsha256 = '{HASH}'"),
                "http(s)",
            ),
            (
                format!("[[source]]\nurl = 'https://x/{{ver}}'\nsha256 = '{HASH}'"),
                "placeholder",
            ),
            (
                format!("[[source]]\nurl = 'https://x/'\nsha256 = '{HASH}'"),
                "filename",
            ),
            (
                format!(
                    "[[source]]\nurl='{url}'\nsha256='{HASH}'\n[[source]]\nurl='{url}'\nsha256='{HASH}'"
                ),
                "two sources",
            ),
            ("[options.'Bad Name']\ndefault = true".into(), "option name"),
            ("backup = ['/etc/foo']".into(), "relative"),
            ("[perms]\n'usr/x' = { mode = '999' }".into(), "bad mode"),
            ("[update]\nsource = 'github'".into(), "needs 'repo'"),
            ("[lint]\nallow = ['everything']".into(), "everything"),
        ] {
            let err = parse(&bad).unwrap_err();
            assert!(
                err.contains(why),
                "{bad:?} should mention {why:?}, got: {err}"
            );
        }
        let wrong_dir = Recipe::parse(
            "name='zlib'\nversion='1'\nsummary=''",
            Path::new("/recipes/xz"),
        );
        assert!(wrong_dir.unwrap_err().contains("doesn't match"));
        let dash = Recipe::parse(
            "name='zlib'\nversion='1-2'\nsummary=''",
            Path::new("/recipes/zlib"),
        );
        assert!(dash.unwrap_err().contains("can't contain '-'"));
    }

    #[test]
    fn placeholders() {
        let v = "2.8.3".parse().unwrap();
        let all = expand("{version} {version_} {major} {major_minor}", &v);
        assert_eq!(all.unwrap(), "2.8.3 2_8_3 2 2.8");
        assert!(expand("{version", &v).is_err());
        assert_eq!(
            url_filename("https://x.org/a/b.tar.gz?raw=1#top"),
            "b.tar.gz"
        );
    }
}
