//! Commands that do something: `-S`, `-R`, `-U` and `-B`.

use std::os::unix::ffi::OsStrExt;
use std::path::Path;
use std::process::ExitCode;

use std::collections::BTreeSet;

use anyhow::{Result, anyhow, bail};
use pacdog_core::archive::Package;
use pacdog_core::build::Builder;
use pacdog_core::db::{Db, Lock};
use pacdog_core::fetch;
use pacdog_core::journal::Current;
use pacdog_core::plan;
use pacdog_core::recipe::Recipe;
use pacdog_core::repo::Repo;
use pacdog_core::transaction::{self, Action, Transaction};
use pacdog_core::types::Reason;

use crate::Context;
use crate::cli::{BuildOpts, InstallFilesOpts, RemoveOpts};
use crate::progress::{Progress, heading};
use crate::ui::{self, list, say};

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
    for action in actions {
        match action {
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
