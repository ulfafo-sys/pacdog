//! The `pacdog` command: parses arguments, calls `pacdog-core`, prints, sets the exit code.

mod cli;
mod daim;
mod query;
mod ui;

use std::process::ExitCode;

use anyhow::{Result, bail};
use pacdog_core::config::Config;
use pacdog_core::repo::Repo;
use pacdog_core::root::Root;

use cli::{Command, Globals};
use ui::say;

/// What every command needs.
pub struct Context {
    pub globals: Globals,
    pub root: Root,
    pub config: Config,
}

impl Context {
    fn new(globals: Globals) -> Result<Self> {
        let root = Root::new(globals.root.as_deref().unwrap_or("/".as_ref()))?;
        let config = match &globals.config {
            Some(path) => Config::load(path, true)?,
            None => Config::load(&root.config(), false)?,
        };
        Ok(Context {
            globals,
            root,
            config,
        })
    }

    fn repo(&self) -> Result<Repo> {
        let dir = self.globals.repo.clone().or(self.config.repo.dir.clone());
        Ok(Repo::load(&dir.unwrap_or_else(|| self.root.repo()))?)
    }
}

fn main() -> ExitCode {
    match run() {
        Ok(code) => code,
        Err(e) => {
            ui::error(format!("{e:#}"));
            ExitCode::FAILURE
        }
    }
}

fn run() -> Result<ExitCode> {
    let (globals, command) = cli::parse(std::env::args_os().skip(1))?;
    match command {
        Command::Help => {
            say!("{}", cli::HELP.trim_end());
            return Ok(ExitCode::SUCCESS);
        }
        Command::Version => {
            say!("{}", daim::PORTRAIT.trim_matches('\n'));
            say!("\n  pacdog {}, named for Daim", env!("CARGO_PKG_VERSION"));
            return Ok(ExitCode::SUCCESS);
        }
        _ => {}
    }
    let ctx = Context::new(globals)?;
    match command {
        Command::Query(opts) => query::query(&ctx, &opts),
        Command::RecipeInfo(names) => query::recipe_info(&ctx, &names),
        Command::Search(words) => query::search(&ctx, &words),
        other if ctx.globals.print => {
            say!("{other:?}");
            Ok(ExitCode::SUCCESS)
        }
        _ => bail!("that operation isn't built yet"),
    }
}
