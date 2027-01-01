//! Asks nvchecker for the newest versions. Its config is generated from the `[update]` sections.

use std::collections::BTreeMap;
use std::fs;
use std::io;
use std::os::unix::process::CommandExt;
use std::path::Path;
use std::process::{Command, ExitStatus, Stdio};
use std::thread::sleep;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use serde::{Deserialize, Serialize};
use toml::{Table, Value};

use crate::error::{Error, IoContext, Result};
use crate::fsutil::{create_dirs, write_atomic};
use crate::recipe::{Recipe, Update, UpdateSource};
use crate::types::{PkgName, Version};
use crate::version::vercmp;

/// How many seconds an answer is good for.
const FRESH: u64 = 24 * 60 * 60;

/// How to run nvchecker.
#[derive(Default)]
pub struct Options<'a> {
    /// API tokens, in nvchecker's format.
    pub keyfile: Option<&'a Path>,
    /// Run it as this user. It hands text from the recipes to a shell, so never run it as root.
    pub user: Option<(u32, u32)>,
    /// Give up after this long.
    pub limit: Option<Duration>,
    /// Hide what nvchecker itself has to say.
    pub quiet: bool,
    /// The file that remembers the answers for a day.
    pub cache: Option<&'a Path>,
    /// Ask about everything again, whatever the cache says.
    pub refresh: bool,
}

#[derive(Debug, Default)]
pub struct Found {
    /// The newest versions, also of packages whose recipe is up to date.
    pub newest: BTreeMap<PkgName, Version>,
    /// Packages nvchecker couldn't find a version for.
    pub missing: Vec<PkgName>,
    pub warnings: Vec<String>,
    /// How many of the answers came from the cache.
    pub remembered: usize,
}

/// One answer in the cache.
#[derive(Debug, Deserialize, Serialize)]
struct Answer {
    /// What was asked. If a recipe's `[update]` section changes, the old answer is worthless.
    question: String,
    version: String,
    /// Seconds since 1970.
    checked: u64,
}

type Answers = BTreeMap<String, Answer>;

impl Answer {
    fn is_fresh(&self, question: &str, now: u64) -> bool {
        // An answer from the future means that the clock was wrong.
        let age = now.checked_sub(self.checked);
        self.question == question && age.is_some_and(|age| age < FRESH)
    }
}

/// Whether upstream's version is newer than the recipe's.
pub fn is_outdated(recipe: &Recipe, upstream: &Version) -> bool {
    vercmp(upstream.as_str(), recipe.version.as_str()).is_gt()
}

/// Whether there is an nvchecker to ask.
pub fn is_available() -> bool {
    let path = std::env::var_os("PATH").unwrap_or_default();
    std::env::split_paths(&path).any(|dir| dir.join("nvchecker").is_file())
}

/// Recipes without an `[update]` section are skipped.
pub fn newest(recipes: &[&Recipe], options: &Options) -> Result<Found> {
    let now = SystemTime::now().duration_since(UNIX_EPOCH);
    let now = now.unwrap_or_default().as_secs();
    // It's only a cache, so a damaged one counts as empty.
    let mut answers: Answers = options
        .cache
        .and_then(|path| fs::read(path).ok())
        .and_then(|json| serde_json::from_slice(&json).ok())
        .unwrap_or_default();

    let mut found = Found::default();
    let mut versions = BTreeMap::new();
    let mut questions = BTreeMap::new();
    let mut open = Table::new();
    for recipe in recipes {
        let Some(update) = &recipe.update else {
            continue;
        };
        let name = recipe.name.to_string();
        let entry = entry(update);
        let question = entry.to_string();
        match answers.get(&name) {
            Some(answer) if !options.refresh && answer.is_fresh(&question, now) => {
                versions.insert(name, answer.version.clone());
                found.remembered += 1;
            }
            _ => {
                open.insert(name.clone(), Value::Table(entry));
                questions.insert(name, question);
            }
        }
    }
    if !open.is_empty() {
        let new = ask(open, options)?;
        for (name, question) in questions {
            if let Some(version) = new.get(&name) {
                let answer = Answer {
                    question,
                    version: version.clone(),
                    checked: now,
                };
                answers.insert(name, answer);
            }
        }
        versions.extend(new);
        if let Some(path) = options.cache
            && let Err(e) = save(path, &answers)
        {
            found
                .warnings
                .push(format!("couldn't remember the versions: {e}"));
        }
    }

    for recipe in recipes {
        let name = &recipe.name;
        let Some(update) = &recipe.update else {
            continue;
        };
        let Some(version) = versions.get(name.as_str()) else {
            found.missing.push(name.clone());
            continue;
        };
        let lower = version.to_lowercase();
        if update
            .ignore
            .iter()
            .any(|w| lower.contains(&w.to_lowercase()))
        {
            continue;
        }
        match version.parse() {
            Ok(version) => _ = found.newest.insert(name.clone(), version),
            Err(why) => found.warnings.push(format!("{name}: {why}")),
        }
    }
    Ok(found)
}

fn save(path: &Path, answers: &Answers) -> Result<()> {
    if let Some(dir) = path.parent() {
        create_dirs(dir)?;
    }
    let json = serde_json::to_vec_pretty(answers).map_err(|e| Error::invalid(path, e))?;
    write_atomic(path, &json)
}

/// Runs nvchecker on these sections of its config.
fn ask(sections: Table, options: &Options) -> Result<BTreeMap<String, String>> {
    let dir = tempfile::tempdir().at("creating", std::env::temp_dir())?;
    let result = dir.path().join("newest.json");
    let mut config = Table::new();
    let mut general = Table::new();
    // nvchecker only saves what it found if it's also told where the old versions are.
    let old = dir.path().join("oldest.json");
    general.insert("oldver".into(), text(&old.to_string_lossy()));
    general.insert("newver".into(), text(&result.to_string_lossy()));
    if let Some(keyfile) = options.keyfile {
        let keyfile = std::path::absolute(keyfile).at("opening", keyfile)?;
        general.insert("keyfile".into(), text(&keyfile.to_string_lossy()));
    }
    config.insert("__config__".into(), Value::Table(general));
    config.extend(sections);
    let path = dir.path().join("nvchecker.toml");
    let config = toml::to_string(&config).map_err(|e| Error::invalid(&path, e))?;
    fs::write(&path, config).at("writing", &path)?;

    let status = run(dir.path(), &path, options)?;
    if !status.success() {
        return Err(Error::other(format!("nvchecker failed ({status})")));
    }
    let json = fs::read_to_string(&result).at("reading", &result)?;
    parse(&json).ok_or_else(|| Error::other("nvchecker's results look different than expected"))
}

/// Runs nvchecker with the config in `dir`, a directory of its own.
fn run(dir: &Path, config: &Path, options: &Options) -> Result<ExitStatus> {
    let mut command = Command::new("nvchecker");
    command
        .args(["--logger", "pretty", "-l", "warning", "-c"])
        .arg(config)
        // git would ask for a login if a repo is gone.
        .env("GIT_TERMINAL_PROMPT", "0")
        .stdin(Stdio::null());
    if options.quiet {
        command.stdout(Stdio::null()).stderr(Stdio::null());
    }
    if let Some((uid, gid)) = options.user {
        for path in [dir, config] {
            std::os::unix::fs::chown(path, Some(uid), Some(gid)).at("giving away", path)?;
        }
        // Nothing of root's. git, for one, gives up if it can't read the settings in $HOME.
        let keep = |name: &str| name == "PATH" || name.to_lowercase().ends_with("_proxy");
        let vars = std::env::vars().filter(|(name, _)| keep(name));
        command
            .env_clear()
            .envs(vars)
            .env("GIT_TERMINAL_PROMPT", "0")
            .env("LANG", "C.UTF-8")
            .env("HOME", dir)
            .current_dir(dir)
            .uid(uid)
            .gid(gid);
    }
    let mut child = command.spawn().map_err(|e| match e.kind() {
        io::ErrorKind::NotFound => Error::other("nvchecker isn't installed"),
        _ => Error::other(format!("starting nvchecker: {e}")),
    })?;
    let started = Instant::now();
    loop {
        if let Some(status) = child.try_wait().at("waiting for", "nvchecker")? {
            return Ok(status);
        }
        if let Some(limit) = options.limit
            && started.elapsed() > limit
        {
            let _ = child.kill();
            let _ = child.wait();
            let seconds = limit.as_secs();
            return Err(Error::other(format!("no answer after {seconds} seconds")));
        }
        sleep(Duration::from_millis(50));
    }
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
fn parse(json: &str) -> Option<BTreeMap<String, String>> {
    let root: serde_json::Value = serde_json::from_str(json).ok()?;
    let packages = match root.get("version") {
        Some(serde_json::Value::Number(_)) => root.get("data"),
        _ => Some(&root),
    };
    let mut found = BTreeMap::new();
    for (name, value) in packages?.as_object()? {
        let version = value.as_str().or_else(|| value.get("version")?.as_str());
        if let Some(version) = version {
            found.insert(name.clone(), version.to_owned());
        }
    }
    Some(found)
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
        assert!(parse("[]").is_none());
    }

    #[test]
    fn answers_get_old() {
        let answer = Answer {
            question: "q".into(),
            version: "1".into(),
            checked: 1_000_000,
        };
        assert!(answer.is_fresh("q", 1_000_000));
        assert!(answer.is_fresh("q", 1_000_000 + FRESH - 1));
        assert!(!answer.is_fresh("q", 1_000_000 + FRESH));
        assert!(!answer.is_fresh("q", 999_999));
        assert!(!answer.is_fresh("other", 1_000_000));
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
