//! `pacdog-bump`: finds new upstream versions and updates the recipes, one commit per package.
//!
//! It asks nvchecker what the newest versions are, downloads the new sources, checks their
//! signatures where upstream signs, and writes the new version and checksums into `pkg.toml`. It
//! never pushes. You review the commits.

use std::collections::BTreeMap;
use std::ffi::OsString;
use std::fs;
use std::path::{Path, PathBuf};
use std::process::{Command, ExitCode};

use anyhow::{Context, Result, anyhow, bail};
use pacdog_core::build::Builder;
use pacdog_core::config::Config;
use pacdog_core::db::Db;
use pacdog_core::event::Event;
use pacdog_core::fetch::{cached_path, download, fetch};
use pacdog_core::gomods;
use pacdog_core::recipe::{Origin, Recipe};
use pacdog_core::repo::Repo;
use pacdog_core::root::Root;
use pacdog_core::types::{PkgName, Version};
use pacdog_core::upstream;
use toml_edit::{DocumentMut, Item, Value};

const HELP: &str = "\
usage: pacdog-bump [options] [NAME | NAME=VERSION]...
       pacdog-bump --go-modules GO.SUM > go.modules

Updates recipes to the newest upstream versions, with one commit per package.
Without names it looks at the packages that are installed.
NAME=VERSION sets a version yourself, without asking nvchecker.
--go-modules makes the list of Go modules that a new recipe needs.

options:
  --repo DIR       the recipe repo (default: the current directory)
  --all            look at every recipe that has an [update] section
  --root DIR       look at what is installed in DIR instead of /
  --refresh        ask about everything again; answers are otherwise good for a day
  --print          only show what's outdated
  --build          build each new version first, and leave out those that fail
  --no-commit      change the files, but don't commit
  --keyfile FILE   API tokens for nvchecker, which are rarely needed
  --config FILE    pacdog config for --build
  --cache DIR      where downloads and builds go (default: ~/.cache/pacdog)
";

#[derive(Default)]
struct Options {
    repo: PathBuf,
    root: PathBuf,
    all: bool,
    refresh: bool,
    print: bool,
    build: bool,
    commit: bool,
    keyfile: Option<PathBuf>,
    config: Option<PathBuf>,
    cache: Option<PathBuf>,
    names: Vec<PkgName>,
    versions: BTreeMap<PkgName, Version>,
    go_sum: Option<PathBuf>,
}

fn main() -> ExitCode {
    match run() {
        Ok(true) => ExitCode::SUCCESS,
        Ok(false) => ExitCode::FAILURE,
        Err(e) => {
            eprintln!("error: {e:#}");
            ExitCode::FAILURE
        }
    }
}

fn parse(args: impl IntoIterator<Item = OsString>) -> Result<Option<Options>> {
    use lexopt::prelude::*;
    let mut opts = Options {
        repo: ".".into(),
        root: "/".into(),
        commit: true,
        ..Options::default()
    };
    let mut p = lexopt::Parser::from_args(args);
    while let Some(arg) = p.next()? {
        match arg {
            Short('h') | Long("help") => return Ok(None),
            Long("repo") => opts.repo = p.value()?.into(),
            Long("root") => opts.root = p.value()?.into(),
            Long("all") => opts.all = true,
            Long("refresh") => opts.refresh = true,
            Long("print") => opts.print = true,
            Long("build") => opts.build = true,
            Long("no-commit") => opts.commit = false,
            Long("keyfile") => opts.keyfile = Some(p.value()?.into()),
            Long("config") => opts.config = Some(p.value()?.into()),
            Long("cache") => opts.cache = Some(p.value()?.into()),
            Long("go-modules") => opts.go_sum = Some(p.value()?.into()),
            Value(v) => {
                let text = v.string()?;
                let name = |s: &str| s.parse::<PkgName>().map_err(|e| anyhow!(e));
                match text.split_once('=') {
                    Some((n, version)) => {
                        let version = version.parse().map_err(|e: String| anyhow!(e))?;
                        opts.versions.insert(name(n)?, version);
                    }
                    None => opts.names.push(name(&text)?),
                }
            }
            _ => return Err(arg.unexpected().into()),
        }
    }
    Ok(Some(opts))
}

/// Returns false if any package couldn't be updated.
fn run() -> Result<bool> {
    let Some(opts) = parse(std::env::args_os().skip(1))? else {
        print!("{HELP}");
        return Ok(true);
    };
    if let Some(path) = &opts.go_sum {
        let go_sum = fs::read_to_string(path).with_context(|| path.display().to_string())?;
        print!("{}", go_modules(&go_sum, "")?);
        return Ok(true);
    }
    let repo_dir = fs::canonicalize(&opts.repo)
        .with_context(|| format!("opening the repo {}", opts.repo.display()))?;
    let repo = Repo::load(&repo_dir)?;
    if repo.recipes.is_empty() {
        bail!("there are no recipes in {}", repo_dir.display());
    }
    let mut ok = true;
    for why in repo.broken.values() {
        eprintln!("warning: skipping a broken recipe: {why}");
        ok = false;
    }

    // Without a home directory there's just nothing to remember the versions in.
    let cache = match &opts.cache {
        Some(dir) => std::path::absolute(dir).map_err(Into::into),
        None => default_cache(),
    };
    let versions = match &cache {
        Ok(dir) => Some(Root::new("/")?.with_user_cache(dir.clone()).versions()),
        Err(_) => None,
    };

    let mut newest = opts.versions.clone();
    if newest.is_empty() || !opts.names.is_empty() {
        let recipes = select(&repo, &opts)?;
        let options = upstream::Options {
            keyfile: opts.keyfile.as_deref(),
            cache: versions.as_deref(),
            refresh: opts.refresh,
            ..Default::default()
        };
        let found = upstream::newest(&recipes, &options)?;
        for name in found.missing {
            eprintln!("warning: nvchecker found no version of {name}");
        }
        for warning in found.warnings {
            eprintln!("warning: {warning}");
        }
        newest.extend(found.newest);
        if found.remembered > 0 {
            eprintln!(
                "{} of {} versions are from the last 24 hours; --refresh asks again",
                found.remembered,
                recipes.len()
            );
        }
    }

    let mut outdated = Vec::new();
    for (name, version) in newest {
        let recipe = repo.get(&name)?;
        if upstream::is_outdated(recipe, &version) {
            println!("{name}: {} -> {version}", recipe.version);
            outdated.push((recipe, version));
        } else if opts.versions.contains_key(&name) {
            bail!("{name} is at {} already", recipe.version);
        }
    }
    if outdated.is_empty() {
        println!("everything is up to date");
    }
    if opts.print || outdated.is_empty() {
        return Ok(ok);
    }

    let config = match &opts.config {
        Some(path) => Config::load(path, true)?,
        None => Config::default(),
    };
    let root = Root::new("/")?.with_user_cache(cache?);
    let builder = Builder::new(&root, &config, repo.revision());
    for (recipe, version) in outdated {
        if let Err(e) = bump(&opts, &repo_dir, &builder, recipe, &version) {
            eprintln!("error: {}: {e:#}", recipe.name);
            ok = false;
        }
    }
    Ok(ok)
}

fn default_cache() -> Result<PathBuf> {
    let cache = std::env::var_os("XDG_CACHE_HOME").map(PathBuf::from);
    let home = || Some(PathBuf::from(std::env::var_os("HOME")?).join(".cache"));
    let cache = cache.or_else(home).context("HOME isn't set; use --cache")?;
    Ok(cache.join("pacdog"))
}

fn select<'a>(repo: &'a Repo, opts: &Options) -> Result<Vec<&'a Recipe>> {
    if opts.names.is_empty() {
        let installed = Db::new(&Root::new(&opts.root)?).installed()?;
        if installed.is_empty() && !opts.all {
            bail!("pacdog hasn't installed anything here; use --all to look at every recipe");
        }
        let wanted = |r: &&Recipe| opts.all || installed.contains_key(&r.name);
        let all = repo.recipes.values();
        return Ok(all.filter(|r| r.update.is_some()).filter(wanted).collect());
    }
    let mut recipes = Vec::new();
    for name in &opts.names {
        let recipe = repo.get(name)?;
        if recipe.update.is_none() {
            bail!("{name} has no [update] section; give the version yourself with {name}=VERSION");
        }
        recipes.push(recipe);
    }
    Ok(recipes)
}

/// Updates one recipe. If anything goes wrong, its files are as they were.
fn bump(
    opts: &Options,
    repo: &Path,
    builder: &Builder,
    old: &Recipe,
    version: &Version,
) -> Result<()> {
    let mut paths = vec![old.dir.join("pkg.toml")];
    let lists = [&old.crates, &old.modules];
    paths.extend(lists.into_iter().flatten().map(|list| old.dir.join(list)));
    if opts.commit {
        let status = git(repo, &["status", "--porcelain", "--"], &paths)?;
        if !status.is_empty() {
            bail!("the recipe has changes that aren't committed; leaving it alone");
        }
    }
    let before = paths.iter().map(fs::read).collect::<Result<Vec<_>, _>>()?;
    let result = change(opts, repo, builder, old, version, &paths);
    if result.is_err() {
        for (path, text) in paths.iter().zip(before) {
            fs::write(path, text)?;
        }
    }
    result
}

fn change(
    opts: &Options,
    repo: &Path,
    builder: &Builder,
    old: &Recipe,
    version: &Version,
    paths: &[PathBuf],
) -> Result<()> {
    let path = &paths[0];
    let mut events = |event: Event| match event {
        Event::Note(text) => println!("  {text}"),
        Event::Warning(text) => eprintln!("warning: {text}"),
        _ => {}
    };

    let mut doc: DocumentMut = fs::read_to_string(path)?.parse()?;
    set(&mut doc["version"], version.as_str().into())?;
    if doc.contains_key("release") {
        set(&mut doc["release"], 1.into())?;
    }
    // First with the old checksums, to get the new URLs.
    let mut new = Recipe::parse(&doc.to_string(), &old.dir).map_err(|e| anyhow!(e))?;
    let mut changed = 0;
    for (i, source) in new.sources.iter_mut().enumerate() {
        let Origin::Url(url) = &source.origin else {
            println!("  check that {} still applies", source.filename);
            continue;
        };
        if source.origin == old.sources[i].origin {
            continue;
        }
        let part = builder
            .root
            .sources()
            .join(format!("bump-{}", source.filename));
        source.sha256 = download(url, &source.filename, &part, &mut events)?;
        fs::rename(&part, cached_path(builder.root, source))?;
        set(
            &mut doc["source"][i]["sha256"],
            source.sha256.to_string().into(),
        )?;
        changed += 1;
    }
    if changed == 0 {
        bail!("no source URL contains the version, so there's nothing new to download");
    }

    if let Some(lock) = &old.crates {
        let name = lock.as_path().file_name().and_then(|n| n.to_str());
        let text = upstream_file(builder.root, &new, name.unwrap_or("Cargo.lock"))?;
        fs::write(old.dir.join(lock), text)?;
    }
    if let Some(list) = &old.modules {
        let go_sum = String::from_utf8(upstream_file(builder.root, &new, "go.sum")?)?;
        let list = old.dir.join(list);
        let text = go_modules(&go_sum, &fs::read_to_string(&list)?)?;
        fs::write(list, text)?;
    }
    if paths.len() > 1 {
        new = Recipe::parse(&doc.to_string(), &old.dir).map_err(|e| anyhow!(e))?;
    }

    // A checksum only shows that we got *a* file. The signature shows it's upstream's.
    let signed = new.sources.iter().any(|s| s.sig.is_some());
    if signed && Command::new("gpgv").arg("--version").output().is_err() {
        bail!("the sources are signed, and checking that needs gpgv");
    }
    let sources = fetch(builder.root, &new, &mut events)?;
    if opts.build {
        println!("  building {} {}", new.name, new.evr());
        builder.build(&new, &sources, &mut events)?;
    }

    let after = doc.to_string();
    Recipe::parse(&after, &old.dir).map_err(|e| anyhow!(e))?;
    let temp = path.with_extension("toml.new");
    fs::write(&temp, after)?;
    fs::rename(&temp, path)?;
    if opts.commit {
        let message = format!("{}: {} → {version}", new.name, old.version);
        git(repo, &["commit", "--quiet", "-m", &message, "--"], paths)?;
        println!("  committed");
    }
    Ok(())
}

/// The list for a `go.sum`. Modules never change, so the ones in the old list keep their checksum.
fn go_modules(go_sum: &str, old: &str) -> Result<String> {
    let old: BTreeMap<&str, &str> = old
        .lines()
        .filter_map(|l| l.split_once("  "))
        .map(|(hash, path)| (path, hash))
        .collect();
    let dir = tempfile::tempdir()?;
    let mut out = String::new();
    for path in gomods::paths(go_sum).map_err(|e| anyhow!(e))? {
        let hash = match old.get(&*path) {
            Some(hash) => (*hash).to_owned(),
            None => {
                let url = format!("{}{path}", gomods::PROXY);
                let to = dir.path().join("module");
                download(&url, &path, &to, &mut |_| {})?.to_string()
            }
        };
        out.push_str(&format!("{hash}  {path}\n"));
    }
    Ok(out)
}

/// A file from the new version: a source of that name, or else the one in the first tarball.
fn upstream_file(root: &Root, new: &Recipe, name: &str) -> Result<Vec<u8>> {
    if let Some(source) = new.sources.iter().find(|s| s.filename == name) {
        return Ok(fs::read(cached_path(root, source))?);
    }
    let tarball = new.sources.iter().find(|s| s.extract);
    let tarball = cached_path(
        root,
        tarball.with_context(|| format!("there's no tarball with a {name}"))?,
    );
    let tar = |args: &[&str]| -> Result<Vec<u8>> {
        let out = Command::new("tar")
            .arg("-f")
            .arg(&tarball)
            .args(args)
            .output()?;
        if !out.status.success() {
            bail!(
                "tar failed: {}",
                String::from_utf8_lossy(&out.stderr).trim()
            );
        }
        Ok(out.stdout)
    };
    let list = String::from_utf8(tar(&["-t"])?)?;
    let top = |l: &&str| l.split_once('/').is_some_and(|(_, file)| file == name);
    let member = list.lines().find(top);
    let member = member.with_context(|| format!("the new version has no {name}"))?;
    tar(&["-xO", "--", member])
}

/// Replaces a value and keeps the spaces and comments around it.
fn set(item: &mut Item, new: Value) -> Result<()> {
    let value = item
        .as_value_mut()
        .context("unexpected layout of pkg.toml")?;
    let decor = value.decor().clone();
    *value = new;
    *value.decor_mut() = decor;
    Ok(())
}

fn git(repo: &Path, args: &[&str], paths: &[PathBuf]) -> Result<String> {
    let mut git = Command::new("git");
    git.arg("-C").arg(repo).args(args).args(paths);
    let out = git.output().context("running git")?;
    if !out.status.success() {
        bail!(
            "git failed: {}",
            String::from_utf8_lossy(&out.stderr).trim()
        );
    }
    Ok(String::from_utf8_lossy(&out.stdout).into_owned())
}
