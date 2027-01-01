//! Commands that only read: `-Q`, `-Si` and `-Ss`.

use std::ffi::OsStr;
use std::os::unix::ffi::OsStrExt;
use std::path::{Path, PathBuf};
use std::process::ExitCode;

use anyhow::{Context as _, Result, anyhow, bail};
use pacdog_core::archive::Package;
use pacdog_core::check::{self, Problem};
use pacdog_core::db::{Db, Installed};
use pacdog_core::files::FileList;
use pacdog_core::meta::{Meta, PkgInfo};
use pacdog_core::recipe::{Recipe, Vendored};
use pacdog_core::types::{PkgName, Reason, RelPath};
use regex::{Regex, RegexBuilder};

use crate::Context;
use crate::cli::{QueryMode, QueryOpts};
use crate::ui::{self, Color, field, list, paint, say};

pub fn query(ctx: &Context, opts: &QueryOpts) -> Result<ExitCode> {
    let db = Db::new(&ctx.root);
    if opts.mode == QueryMode::Owner {
        return owner(ctx, &opts.targets);
    }
    if opts.package_file {
        return package_files(ctx, opts);
    }

    if let Ok(Some(journal)) = pacdog_core::transaction::interrupted(&ctx.root)
        && journal.current.is_some()
        && !db.is_locked()
    {
        ui::warn("the last run was interrupted; the next -S, -R or -U can finish it");
    }

    let installed = db.installed()?;
    let mut found = true;
    let mut selected: Vec<&Meta> = Vec::new();
    let search = opts.mode == QueryMode::Search;
    if search {
        let words: Vec<String> = opts
            .targets
            .iter()
            .map(|t| t.to_string_lossy().into_owned())
            .collect();
        let patterns = patterns(&words)?;
        let matching = |m: &&Meta| matches(&patterns, &m.pkg.name, &m.pkg.summary);
        selected.extend(installed.values().filter(matching));
    } else if opts.targets.is_empty() {
        selected.extend(installed.values());
    }
    for target in opts.targets.iter().filter(|_| !search) {
        match target.to_str().and_then(|t| installed.get(t)) {
            Some(meta) => selected.push(meta),
            None => {
                ui::error(format!("package '{}' is not installed", target.display()));
                found = false;
            }
        }
    }
    filter(ctx, opts, &installed, &mut selected)?;

    let mut ok = found;
    for meta in &selected {
        match opts.mode {
            QueryMode::Info => {
                info(&meta.pkg, Some((meta, &installed)));
                say!();
            }
            QueryMode::Files => files(ctx, &meta.pkg.name, &db.files(&meta.pkg.name)?),
            QueryMode::Check => ok &= check_files(ctx, meta, &db.files(&meta.pkg.name)?)?,
            _ if ctx.globals.quiet => say!("{}", meta.pkg.name),
            _ => {
                let evr = paint(Color::Green, meta.pkg.evr());
                say!("{} {evr}", paint(Color::Bold, &meta.pkg.name));
                if search {
                    say!("    {}", meta.pkg.summary);
                }
            }
        }
    }
    // Like pacman, a filter that matches nothing counts as "no".
    let filtered = search || opts.explicit || opts.deps || opts.unrequired || opts.foreign;
    Ok(if ok && !(filtered && selected.is_empty()) {
        ExitCode::SUCCESS
    } else {
        ExitCode::FAILURE
    })
}

/// `-Qp`: the same questions, asked of package files.
fn package_files(ctx: &Context, opts: &QueryOpts) -> Result<ExitCode> {
    for target in &opts.targets {
        let package = Package::open(Path::new(target))?;
        match opts.mode {
            QueryMode::Info => {
                info(&package.info, None);
                say!();
            }
            QueryMode::Files => files(ctx, &package.info.name, &package.files),
            _ => say!("{} {}", package.info.name, package.info.evr()),
        }
    }
    Ok(ExitCode::SUCCESS)
}

fn filter(
    ctx: &Context,
    opts: &QueryOpts,
    installed: &Installed,
    selected: &mut Vec<&Meta>,
) -> Result<()> {
    if opts.explicit {
        selected.retain(|m| m.reason == Reason::Explicit);
    }
    if opts.deps {
        selected.retain(|m| m.reason == Reason::Dependency);
    }
    if opts.unrequired {
        selected.retain(|m| check::required_by(&m.pkg, installed).is_empty());
    }
    if opts.foreign {
        let repo = ctx.repo()?;
        selected.retain(|m| !repo.recipes.contains_key(&m.pkg.name));
    }
    Ok(())
}

pub fn info(pkg: &PkgInfo, installed: Option<(&Meta, &Installed)>) {
    field("Name", &pkg.name);
    field("Version", pkg.evr());
    field("Description", &pkg.summary);
    field("URL", &pkg.url);
    field("Licenses", list(&pkg.license));
    field("Provides", list(&pkg.provides));
    field("Depends On", list(&pkg.deps));
    if let Some((_, all)) = installed {
        field("Required By", list(check::required_by(pkg, all)));
    }
    field("Conflicts With", list(&pkg.conflicts));
    field("Options", options(pkg.options.iter().map(|(n, v)| (n, *v))));
    field("Installed Size", ui::size(pkg.size));
    field("Built", pkg.built);
    field(
        "Recipe Commit",
        pkg.recipe_rev.as_deref().unwrap_or("unknown"),
    );
    if let Some((meta, _)) = installed {
        field("Installed", meta.installed);
        field("Reason", meta.reason);
    }
    field("Libraries", list(&pkg.sonames_provided));
}

/// Shows options as `+ssl -static`.
fn options<'a>(options: impl Iterator<Item = (&'a String, bool)>) -> String {
    list(options.map(|(name, on)| format!("{}{name}", if on { '+' } else { '-' })))
}

pub fn files(ctx: &Context, name: &PkgName, files: &FileList) {
    for (path, entry) in &files.0 {
        let slash = if entry.is_dir() { "/" } else { "" };
        let path = ctx.root.path(path);
        if ctx.globals.quiet {
            say!("{}{slash}", path.display());
        } else {
            say!("{} {}{slash}", paint(Color::Bold, name), path.display());
        }
    }
}

fn owner(ctx: &Context, targets: &[std::ffi::OsString]) -> Result<ExitCode> {
    let owners = Db::new(&ctx.root).owners()?;
    let mut code = ExitCode::SUCCESS;
    for target in targets {
        let path = locate(ctx, target)?;
        match owners.get(&path) {
            Some(names) if ctx.globals.quiet => say!("{}", list(names)),
            Some(names) => {
                let full = ctx.root.path(&path);
                say!("{} is owned by {}", full.display(), list(names));
            }
            None => {
                ui::error(format!("no package owns {}", target.display()));
                code = ExitCode::FAILURE;
            }
        }
    }
    Ok(code)
}

/// Turns what the user typed into a path in the root. A bare command name is looked up in
/// `usr/bin` and `usr/sbin`.
fn locate(ctx: &Context, target: &OsStr) -> Result<RelPath> {
    let path = Path::new(target);
    let base = ctx.root.base();
    let mut candidates: Vec<PathBuf> = Vec::new();
    if path.is_absolute() {
        candidates.push(path.strip_prefix(base).unwrap_or(path).to_owned());
    } else {
        let full = std::env::current_dir()?.join(path);
        if let Ok(inside) = full.strip_prefix(base) {
            candidates.push(inside.to_owned());
        }
        if !target.as_bytes().contains(&b'/') {
            candidates.extend(["usr/bin", "usr/sbin"].map(|d| Path::new(d).join(path)));
        }
        candidates.push(path.to_owned());
    }
    let mut first = None;
    for candidate in candidates {
        let relative = candidate.strip_prefix("/").unwrap_or(&candidate);
        let Ok(rel) = RelPath::new(relative) else {
            continue;
        };
        let rel = ctx.root.resolve(&rel)?;
        if ctx.root.path(&rel).symlink_metadata().is_ok() {
            return Ok(rel);
        }
        first.get_or_insert(rel);
    }
    first.ok_or_else(|| anyhow!("can't make sense of the path '{}'", path.display()))
}

fn check_files(ctx: &Context, meta: &Meta, files: &FileList) -> Result<bool> {
    let name = &meta.pkg.name;
    let problems = check::verify(&ctx.root, &meta.pkg, files)?;
    let mut bad = 0;
    for (path, problem) in &problems {
        let path = ctx.root.path(path);
        // Editing a config file is what config files are for.
        if *problem == Problem::EditedConfig {
            if ctx.globals.verbose {
                say!("{name}: {} ({problem})", path.display());
            }
            continue;
        }
        bad += 1;
        ui::warn(format!("{name}: {} ({problem})", path.display()));
    }
    if !ctx.globals.quiet || bad > 0 {
        say!("{name}: {} files, {bad} problems", files.0.len());
    }
    Ok(bad == 0)
}

pub fn recipe_info(ctx: &Context, targets: &[PkgName]) -> Result<ExitCode> {
    let repo = ctx.repo()?;
    let installed = Db::new(&ctx.root).installed()?;
    for name in targets {
        let r = repo.get(name)?;
        let chosen = ctx.config.options_for(r)?;
        field("Name", &r.name);
        field("Version", r.evr());
        field("Description", &r.summary);
        field("URL", &r.url);
        field("Licenses", list(&r.license));
        field("Provides", list(&r.provides));
        field("Depends On", list(r.runtime_deps(&chosen)));
        field("Build Deps", list(r.build_deps(&chosen)));
        field("Conflicts With", list(&r.conflicts));
        for (option, def) in &r.options {
            let sign = if chosen[option] { '+' } else { '-' };
            let text = format!("{sign}{option}  {}", def.help);
            field("Option", text.trim_end());
        }
        for source in r.sources.iter().filter(|s| s.vendored.is_none()) {
            field("Source", &source.filename);
        }
        for (label, kind, list) in [
            ("Crates", Vendored::Crate, &r.crates),
            ("Go Modules", Vendored::Module, &r.modules),
        ] {
            if let Some(list) = list {
                let count = r.sources.iter().filter(|s| s.vendored == Some(kind));
                field(label, format!("{} from {list}", count.count()));
            }
        }
        let state = match installed.get(name) {
            Some(meta) => meta.pkg.evr().to_string(),
            None => "no".into(),
        };
        field("Installed", state);
        say!();
    }
    Ok(ExitCode::SUCCESS)
}

/// Search words are regular expressions, as in pacman. Case doesn't matter.
fn patterns(words: &[String]) -> Result<Vec<Regex>> {
    let compile = |word: &String| {
        RegexBuilder::new(word)
            .case_insensitive(true)
            .build()
            .with_context(|| format!("'{word}' isn't a valid regular expression"))
    };
    words.iter().map(compile).collect()
}

/// Every pattern has to match the name or the description.
fn matches(patterns: &[Regex], name: &PkgName, summary: &str) -> bool {
    patterns
        .iter()
        .all(|p| p.is_match(name.as_str()) || p.is_match(summary))
}

pub fn search(ctx: &Context, words: &[String]) -> Result<ExitCode> {
    let repo = ctx.repo()?;
    if repo.recipes.is_empty() {
        bail!(
            "there are no recipes in {}; sync them with -Sy",
            repo.dir.display()
        );
    }
    for (name, why) in &repo.broken {
        ui::warn(format!("skipping broken recipe {name}: {why}"));
    }
    let installed = Db::new(&ctx.root)
        .installed()
        .context("reading the database")?;
    let patterns = patterns(words)?;
    let matching = |r: &&Recipe| matches(&patterns, &r.name, &r.summary);
    let mut code = ExitCode::FAILURE;
    for r in repo.recipes.values().filter(matching) {
        code = ExitCode::SUCCESS;
        if ctx.globals.quiet {
            say!("{}", r.name);
            continue;
        }
        let state = match installed.get(&r.name) {
            Some(m) if m.pkg.evr() == r.evr() => paint(Color::Blue, " [installed]"),
            Some(m) => paint(Color::Blue, format!(" [installed: {}]", m.pkg.evr())),
            None => String::new(),
        };
        let evr = paint(Color::Green, r.evr());
        say!("{} {evr}{state}", paint(Color::Bold, &r.name));
        say!("    {}", r.summary);
    }
    Ok(code)
}
