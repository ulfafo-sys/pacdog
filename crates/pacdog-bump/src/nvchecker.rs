//! Asks nvchecker for the newest versions. Its config is generated from the `[update]` sections.

use std::collections::BTreeMap;
use std::fs;
use std::path::Path;
use std::process::Command;

use anyhow::{Context, Result, bail};
use pacdog_core::recipe::{Recipe, Update, UpdateSource};
use pacdog_core::types::{PkgName, Version};
use toml::{Table, Value};

/// Packages nvchecker couldn't find a version for are left out, with a warning.
pub fn newest(recipes: &[&Recipe], keyfile: Option<&Path>) -> Result<BTreeMap<PkgName, Version>> {
    let dir = tempfile::tempdir()?;
    let result = dir.path().join("newest.json");
    let mut config = Table::new();
    let mut general = Table::new();
    // nvchecker only saves what it found if it's also told where the old versions are.
    let old = dir.path().join("oldest.json");
    general.insert("oldver".into(), text(&old.to_string_lossy()));
    general.insert("newver".into(), text(&result.to_string_lossy()));
    if let Some(keyfile) = keyfile {
        let keyfile = std::path::absolute(keyfile)?;
        general.insert("keyfile".into(), text(&keyfile.to_string_lossy()));
    }
    config.insert("__config__".into(), Value::Table(general));
    for recipe in recipes {
        if let Some(update) = &recipe.update {
            config.insert(recipe.name.to_string(), Value::Table(entry(update)));
        }
    }
    let path = dir.path().join("nvchecker.toml");
    fs::write(&path, toml::to_string(&config)?)?;

    let status = Command::new("nvchecker")
        .args(["--logger", "pretty", "-l", "warning", "-c"])
        .arg(&path)
        // git would ask for a login if a repo is gone.
        .env("GIT_TERMINAL_PROMPT", "0")
        .status()
        .context("starting nvchecker (on Arch: pacman -S nvchecker)")?;
    if !status.success() {
        bail!("nvchecker failed ({status})");
    }
    let found = parse(&fs::read_to_string(&result).context("reading nvchecker's results")?)?;

    let mut newest = BTreeMap::new();
    for recipe in recipes {
        let name = &recipe.name;
        let Some(version) = found.get(name.as_str()) else {
            eprintln!("warning: nvchecker found no version of {name}");
            continue;
        };
        let ignore = recipe.update.iter().flat_map(|u| &u.ignore);
        let mut ignore = ignore.map(|w| w.to_lowercase());
        if ignore.any(|word| version.to_lowercase().contains(&word)) {
            continue;
        }
        match version.parse() {
            Ok(version) => _ = newest.insert(name.clone(), version),
            Err(why) => eprintln!("warning: {name}: {why}"),
        }
    }
    Ok(newest)
}

fn text(s: &str) -> Value {
    Value::String(s.into())
}

/// One section of nvchecker's config.
fn entry(update: &Update) -> Table {
    let mut t = Table::new();
    let mut put = |key: &str, value: Value| _ = t.insert(key.into(), value);
    let field = |f: &Option<String>| text(f.as_deref().unwrap_or_default());
    match update.source {
        UpdateSource::Github => {
            // Not nvchecker's own GitHub source: without a token that only gets 60 answers an hour.
            let repo = update.repo.as_deref().unwrap_or_default();
            put("source", text("git"));
            put("git", text(&format!("https://github.com/{repo}.git")));
        }
        UpdateSource::Gitlab => {
            put("source", text("gitlab"));
            put("gitlab", field(&update.repo));
            put("use_max_tag", true.into());
            if update.host.is_some() {
                put("host", field(&update.host));
            }
        }
        UpdateSource::Git => {
            put("source", text("git"));
            put("git", field(&update.url));
        }
        UpdateSource::Regex => {
            put("source", text("regex"));
            put("url", field(&update.url));
            put("regex", field(&update.regex));
        }
        UpdateSource::Pypi => {
            put("source", text("pypi"));
            put("pypi", field(&update.package));
        }
        UpdateSource::Crates => {
            put("source", text("cratesio"));
            put("cratesio", field(&update.package));
        }
        UpdateSource::GnuFtp => {
            let package = update.package.as_deref().unwrap_or_default();
            put("source", text("regex"));
            put("url", text(&format!("https://ftp.gnu.org/gnu/{package}/")));
            let pattern = format!(r"{}-(\d[\d.]*)\.tar\.", escape(package));
            put("regex", text(&pattern));
        }
    }
    for (key, value) in [
        ("prefix", &update.prefix),
        ("from_pattern", &update.from_pattern),
        ("to_pattern", &update.to_pattern),
    ] {
        if value.is_some() {
            put(key, field(value));
        }
    }
    let has_tags = matches!(
        update.source,
        UpdateSource::Github | UpdateSource::Gitlab | UpdateSource::Git
    );
    if has_tags && (update.prefix.is_some() || update.from_pattern.is_none()) {
        // Repos have all sorts of tags. Only look at the prefix followed by a plain version, or
        // `tiny-curl-8.4.0` would count as the newest curl.
        let prefix = escape(update.prefix.as_deref().unwrap_or_default());
        put("include_regex", text(&format!(r"{prefix}\d[\w.]*")));
    }
    if !update.ignore.is_empty() {
        let words: Vec<String> = update.ignore.iter().map(|w| escape(w)).collect();
        put(
            "exclude_regex",
            text(&format!("(?i).*({}).*", words.join("|"))),
        );
    }
    t
}

fn escape(s: &str) -> String {
    let mut out = String::new();
    for c in s.chars() {
        if !c.is_alphanumeric() && c != '_' {
            out.push('\\');
        }
        out.push(c);
    }
    out
}

/// Reads nvchecker's results. Version 2 of the format has more detail per package than version 1.
fn parse(json: &str) -> Result<BTreeMap<String, String>> {
    let root: serde_json::Value = serde_json::from_str(json)?;
    let packages = match root.get("version") {
        Some(serde_json::Value::Number(_)) => root.get("data"),
        _ => Some(&root),
    };
    let packages = packages.and_then(|p| p.as_object());
    let mut found = BTreeMap::new();
    for (name, value) in packages.context("nvchecker's results look different than expected")? {
        let version = value.as_str().or_else(|| value.get("version")?.as_str());
        if let Some(version) = version {
            found.insert(name.clone(), version.to_owned());
        }
    }
    Ok(found)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn result_formats() {
        let old = parse(r#"{"zlib": "1.3.2"}"#).unwrap();
        let new = parse(r#"{"version": 2, "data": {"zlib": {"version": "1.3.2", "url": "x"}}}"#);
        assert_eq!(old, new.unwrap());
        assert_eq!(old["zlib"], "1.3.2");
        assert!(parse("[]").is_err());
    }

    #[test]
    fn config_entries() {
        let make = |toml: &str| entry(&toml::from_str(toml).unwrap());
        let github = make("source='github'\nrepo='a/b'\nprefix='v'\nignore=['rc','beta']");
        assert_eq!(github["git"].as_str(), Some("https://github.com/a/b.git"));
        assert_eq!(github["exclude_regex"].as_str(), Some("(?i).*(rc|beta).*"));
        assert_eq!(github["include_regex"].as_str(), Some(r"v\d[\w.]*"));
        // Without a prefix there's no telling what the pattern is meant to match.
        let pattern = make("source='git'\nurl='x'\nfrom_pattern='R_(.*)'\nto_pattern='x'");
        assert!(!pattern.contains_key("include_regex"));
        let gnu = make("source='gnu-ftp'\npackage='libtool'");
        assert_eq!(gnu["regex"].as_str(), Some(r"libtool-(\d[\d.]*)\.tar\."));
    }
}
