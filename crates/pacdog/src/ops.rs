//! Commands that do something: `-S`, `-R`, `-D`, `-U` and `-B`.

use std::os::unix::ffi::OsStrExt;
use std::path::Path;
use std::process::ExitCode;
use std::time::Duration;

use std::collections::BTreeSet;

use anyhow::{Context as _, Result, anyhow, bail};
use pacdog_core::archive::Package;
use pacdog_core::build::Builder;
use pacdog_core::cache;
use pacdog_core::db::{Db, Lock};
use pacdog_core::fetch;
use pacdog_core::journal::Current;
use pacdog_core::plan;
use pacdog_core::recipe::Recipe;
use pacdog_core::repo::Repo;
use pacdog_core::resolve::Request;
use pacdog_core::sonames;
use pacdog_core::state::State;
use pacdog_core::sync;
use pacdog_core::transaction::{self, Action, Transaction};
use pacdog_core::types::Reason;
use pacdog_core::upstream;

use crate::Context;
use crate::cli::{BuildOpts, InstallFilesOpts, MarkOpts, RemoveOpts, SyncOpts};
use crate::progress::{Progress, heading};
use crate::ui::{self, list, say};

/// `-S`, `-Su` and `-Sy`
pub fn sync(ctx: &Context, opts: &SyncOpts) -> Result<ExitCode> {
    let lock = begin(ctx)?;
    if opts.refresh > 0 && lock.is_some() {
        heading("Updating the recipes");
        let mut progress = Progress::new(ctx.config.i_love_daim);
        let mut events = |event: pacdog_core::event::Event| progress.handle(event);
        sync::sync(&ctx.root, &ctx.config.repo, opts.refresh > 1, &mut events)?;
    }
    if opts.targets.is_empty() && !opts.upgrade {
        return Ok(ExitCode::SUCCESS);
    }

    let repo = ctx.repo()?;
    if repo.recipes.is_empty() {
        bail!(
            "there are no recipes in {}; sync them with -Sy",
            repo.dir.display()
        );
    }
    let builder = Builder::new(&ctx.root, &ctx.config, repo.revision());
    let state = State::load(&ctx.root)?;
    let broken = sonames::broken(&state.installed, |s| state.is_library_on_disk(s));
    let request = Request {
        targets: opts.targets.clone(),
        upgrade: opts.upgrade,
        needed: opts.needed,
        reason: opts.asdeps.then_some(Reason::Dependency),
        broken: if opts.upgrade {
            broken.into_keys().collect()
        } else {
            BTreeSet::new()
        },
    };
    let plan = transaction::plan_sync(&builder, &repo, &state, &request, opts.force_build)?;
    for warning in plan.warnings {
        ui::warn(warning);
    }
    let mut actions = plan.actions;
    if opts.fetch_only {
        actions.retain(|a| matches!(a, Action::Fetch { .. }));
    }
    if lock.is_some() {
        look_upstream(ctx, &builder, &repo, &actions, opts);
    }
    let transaction = Transaction {
        actions,
        overwrite: opts.overwrite.clone(),
        ..Default::default()
    };
    carry_out(ctx, &repo, &transaction, lock)
}

/// Tells which of the packages being installed have a newer version upstream. `pacdog-bump` only
/// keeps an eye on what's installed already, so the recipes of other packages can be old. This is
/// no reason to stop: without an answer, it's the recipe's version as always.
fn look_upstream(
    ctx: &Context,
    builder: &Builder,
    repo: &Repo,
    actions: &[Action],
    opts: &SyncOpts,
) {
    let recipes: Vec<&Recipe> = actions
        .iter()
        .filter_map(|action| match action {
            Action::Install { name, from, .. } if from.is_none() || opts.targets.contains(name) => {
                repo.get(name).ok().filter(|r| r.update.is_some())
            }
            _ => None,
        })
        .collect();
    if recipes.is_empty() || !upstream::is_available() {
        return;
    }
    heading("Looking for newer versions");
    let cache = ctx.root.versions();
    let found = builder.build_user().and_then(|user| {
        let options = upstream::Options {
            user,
            limit: Some(Duration::from_secs(30)),
            quiet: true,
            cache: Some(&cache),
            refresh: opts.refresh > 1,
            ..Default::default()
        };
        upstream::newest(&recipes, &options)
    });
    let found = match found {
        Ok(found) => found,
        Err(e) => return ui::warn(format!("couldn't look for newer versions: {e}")),
    };
    for recipe in recipes {
        if let Some(version) = found.newest.get(&recipe.name)
            && upstream::is_outdated(recipe, version)
        {
            ui::warn(format!(
                "{} {version} is out, but the recipe is for {}",
                recipe.name, recipe.version
            ));
        }
    }
    for warning in found.warnings {
        ui::warn(warning);
    }
    if !found.missing.is_empty() {
        let missing = list(found.missing);
        ui::warn(format!("couldn't find the newest version of: {missing}"));
    }
}

/// `-Sc`
pub fn clean_cache(ctx: &Context) -> Result<ExitCode> {
    let _lock = begin(ctx)?;
    let installed = Db::new(&ctx.root).installed()?;
    let doomed = cache::unneeded(&ctx.root, &ctx.repo()?, &installed, ctx.config.keep)?;
    if doomed.is_empty() {
        say!("  nothing to clean");
        return Ok(ExitCode::SUCCESS);
    }
    for (path, size) in &doomed {
        say!("  {:>10}  {}", ui::size(*size), path.display());
    }
    let total = ui::size(doomed.iter().map(|(_, size)| size).sum());
    if ctx.globals.print {
        return Ok(ExitCode::SUCCESS);
    }
    if !ctx.globals.noconfirm && !ui::confirm(&format!("Delete these ({total})?")) {
        return Ok(ExitCode::FAILURE);
    }
    for (path, _) in &doomed {
        std::fs::remove_file(path).with_context(|| format!("deleting {}", path.display()))?;
    }
    say!("  freed {total}");
    Ok(ExitCode::SUCCESS)
}

/// `-R`
pub fn remove(ctx: &Context, opts: &RemoveOpts) -> Result<ExitCode> {
    let lock = begin(ctx)?;
    let installed = Db::new(&ctx.root).installed()?;
    let transaction = Transaction {
        actions: plan::remove(&installed, &opts.targets, opts.recursive, opts.cascade)?,
        nosave: opts.nosave,
        ..Default::default()
    };
    carry_out(ctx, &Repo::default(), &transaction, lock)
}

/// `-D`
pub fn mark(ctx: &Context, opts: &MarkOpts) -> Result<ExitCode> {
    let _lock = begin(ctx)?;
    let db = Db::new(&ctx.root);
    // All of them first, so a typo doesn't leave the job half done.
    for name in &opts.targets {
        db.require(name)?;
    }
    for name in &opts.targets {
        let old = db.require(name)?.reason;
        let new = opts.reason;
        if old == new {
            say!("{name} is already marked as {new}");
            continue;
        }
        if !ctx.globals.print {
            db.set_reason(name, new)?;
        }
        say!("{name}: {old} -> {new}");
    }
    Ok(ExitCode::SUCCESS)
}

/// `-U`
pub fn install_files(ctx: &Context, opts: &InstallFilesOpts) -> Result<ExitCode> {
    let lock = begin(ctx)?;
    let mut packages = Vec::new();
    for path in &opts.targets {
        // The journal needs a path that still works from another directory.
        packages.push(Package::open(&std::path::absolute(path)?)?);
    }
    let installed = Db::new(&ctx.root).installed()?;
    let reason = opts.asdeps.then_some(Reason::Dependency);
    let provided = &ctx.config.build.provided;
    let transaction = Transaction {
        actions: plan::install_files(&installed, &packages, opts.needed, reason, provided)?,
        overwrite: opts.overwrite.clone(),
        ..Default::default()
    };
    carry_out(ctx, &Repo::default(), &transaction, lock)
}

/// Takes the lock and deals with whatever an interrupted run left behind. With `--print` nothing
/// is going to change, so there's no lock.
fn begin(ctx: &Context) -> Result<Option<Lock>> {
    if ctx.globals.print {
        return Ok(None);
    }
    if ctx.root.is_system() && !crate::is_root() {
        bail!("changing the system needs root (--print shows the plan without it)");
    }
    let lock = Db::new(&ctx.root).lock()?;
    let Some(journal) = transaction::interrupted(&ctx.root)? else {
        return Ok(Some(lock));
    };
    let finish = match &journal.current {
        None => {
            ui::warn("the last run was interrupted between two packages");
            true
        }
        Some(Current::Staging { name, .. }) => {
            ui::warn(format!(
                "the last run was interrupted before {name} was installed; cleaning up"
            ));
            true
        }
        Some(Current::Installing { name, .. }) => {
            ui::warn(format!(
                "the last run was interrupted while installing {name}"
            ));
            ctx.globals.noconfirm || ui::confirm("Finish installing it?")
        }
        Some(Current::Removing { name, .. }) => {
            ui::warn(format!(
                "the last run was interrupted while removing {name}"
            ));
            ctx.globals.noconfirm || ui::confirm("Finish removing it?")
        }
    };
    if !finish {
        bail!("nothing else can be done until that's finished (-Qk shows what's wrong)");
    }
    let mut progress = Progress::new(ctx.config.i_love_daim);
    transaction::recover(&ctx.root, &lock, &mut |event| progress.handle(event))?;
    if !journal.remaining.is_empty() {
        say!(
            "  these were still to be done: {}",
            journal.remaining.join(", ")
        );
    }
    Ok(Some(lock))
}

/// Shows the plan, asks, and runs it.
fn carry_out(
    ctx: &Context,
    repo: &Repo,
    transaction: &Transaction,
    lock: Option<Lock>,
) -> Result<ExitCode> {
    let actions = &transaction.actions;
    let Some(lock) = lock else {
        for action in actions {
            say!("{action}");
        }
        return Ok(ExitCode::SUCCESS);
    };
    if actions.is_empty() {
        say!("  nothing to do");
        return Ok(ExitCode::SUCCESS);
    }

    let built: BTreeSet<_> = actions
        .iter()
        .filter_map(|a| match a {
            Action::Build { name, .. } => Some(name),
            _ => None,
        })
        .collect();
    heading("Plan");
    let only_fetching = actions.iter().all(|a| matches!(a, Action::Fetch { .. }));
    for action in actions {
        match action {
            _ if only_fetching => say!("  {action}"),
            Action::Install { name, .. } if built.contains(name) => say!("  {action}  (build)"),
            Action::Install { .. } | Action::Remove { .. } => say!("  {action}"),
            Action::Fetch { .. } | Action::Build { .. } => {}
        }
    }
    if !ctx.globals.noconfirm && !ui::confirm("Proceed?") {
        return Ok(ExitCode::FAILURE);
    }

    let builder = Builder::new(&ctx.root, &ctx.config, repo.revision());
    let mut progress = Progress::new(ctx.config.i_love_daim);
    let mut events = |event: pacdog_core::event::Event| progress.handle(event);
    transaction::execute(transaction, &builder, repo, &lock, &mut events)?;
    Ok(ExitCode::SUCCESS)
}

/// `-B`: build packages without installing them.
pub fn build(ctx: &Context, opts: &BuildOpts) -> Result<ExitCode> {
    let repo = ctx.repo()?;
    if opts.lint {
        let mut problems = repo.lint();
        for recipe in repo.recipes.values() {
            problems.extend(ctx.config.options_for(recipe).err().map(|e| e.to_string()));
        }
        for problem in &problems {
            ui::error(problem);
        }
        say!(
            "{} recipes, {} problems",
            repo.recipes.len(),
            problems.len()
        );
        return Ok(if problems.is_empty() {
            ExitCode::SUCCESS
        } else {
            ExitCode::FAILURE
        });
    }

    let mut recipes = Vec::new();
    for target in &opts.targets {
        recipes.push(if target.as_bytes().contains(&b'/') {
            Recipe::load(&std::path::absolute(Path::new(target))?)?
        } else {
            let name = target.to_str().unwrap_or_default();
            repo.get(&name.parse().map_err(|e: String| anyhow!(e))?)?
                .clone()
        });
    }

    let builder = Builder::new(&ctx.root, &ctx.config, repo.revision());
    let mut todo = Vec::new();
    for recipe in &recipes {
        if let Some(package) = builder.cached(recipe)?
            && !opts.force
        {
            say!(
                "{} {} is already built (-f builds it again):",
                recipe.name,
                recipe.evr()
            );
            say!("  {}", package.path.display());
            continue;
        }
        let missing = builder.missing_deps(recipe)?;
        if !missing.is_empty() {
            bail!(
                "{} needs these packages to build, and they aren't installed in {}: {}",
                recipe.name,
                builder.buildroot.display(),
                list(missing)
            );
        }
        todo.push(recipe);
    }
    if ctx.globals.print {
        for recipe in todo {
            say!("build {} {}", recipe.name, recipe.evr());
        }
        return Ok(ExitCode::SUCCESS);
    }

    let mut progress = Progress::new(ctx.config.i_love_daim);
    let mut events = |event: pacdog_core::event::Event| progress.handle(event);
    let mut fetched = Vec::new();
    for recipe in &todo {
        fetched.push(fetch::fetch(&ctx.root, recipe, &mut events)?);
    }
    for (recipe, sources) in todo.iter().zip(fetched) {
        let package = builder.build(recipe, &sources, &mut events)?;
        say!("{}", package.path.display());
    }
    Ok(ExitCode::SUCCESS)
}
