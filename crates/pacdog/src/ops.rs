//! Commands that do something: `-S`, `-R`, `-U` and `-B`.

use std::os::unix::ffi::OsStrExt;
use std::path::Path;
use std::process::ExitCode;

use anyhow::{Result, anyhow, bail};
use pacdog_core::build::Builder;
use pacdog_core::fetch;
use pacdog_core::recipe::Recipe;

use crate::Context;
use crate::cli::BuildOpts;
use crate::progress::Progress;
use crate::ui::{self, list, say};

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
