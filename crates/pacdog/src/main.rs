//! The `pacdog` command: parses arguments, calls `pacdog-core`, prints, sets the exit code.

mod cli;
mod daim;
mod ops;
mod progress;
mod query;
mod ui;

use std::path::PathBuf;
use std::process::ExitCode;

use anyhow::Result;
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
        let mut root = Root::new(globals.root.as_deref().unwrap_or("/".as_ref()))?;
        let mut config = match &globals.config {
            Some(path) => Config::load(path, true)?,
            None => Config::load(&root.config(), false)?,
        };
        // The command line wins over the config file.
        if globals.buildroot.is_some() {
            config.build.root = globals.buildroot.clone();
        }
        if globals.repo.is_some() {
            config.repo.dir = globals.repo.clone();
        }
        // A normal user can still build packages, just not in /var.
        if root.is_system() && !is_root() {
            let cache = std::env::var_os("XDG_CACHE_HOME").map(PathBuf::from);
            let home = || Some(PathBuf::from(std::env::var_os("HOME")?).join(".cache"));
            if let Some(cache) = cache.or_else(home) {
                root = root.with_user_cache(cache.join("pacdog"));
            }
        }
        Ok(Context {
            globals,
            root,
            config,
        })
    }

    fn repo(&self) -> Result<Repo> {
        let dir = self.config.repo.dir.clone();
        Ok(Repo::load(&dir.unwrap_or_else(|| self.root.repo()))?)
    }
}

fn is_root() -> bool {
    // SAFETY: geteuid can't fail and touches no memory.
    unsafe { libc::geteuid() == 0 }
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
        Command::Build(opts) => ops::build(&ctx, &opts),
        Command::Remove(opts) => ops::remove(&ctx, &opts),
        Command::Mark(opts) => ops::mark(&ctx, &opts),
        Command::InstallFiles(opts) => ops::install_files(&ctx, &opts),
        Command::Sync(opts) => ops::sync(&ctx, &opts),
        Command::CleanCache => ops::clean_cache(&ctx),
        Command::Help | Command::Version => unreachable!("handled above"),
    }
}
