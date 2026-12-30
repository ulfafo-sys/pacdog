//! Carries out a plan.

use std::collections::{BTreeMap, BTreeSet, VecDeque};
use std::fmt;
use std::path::{Path, PathBuf};

use crate::archive::Package;
use crate::build::Builder;
use crate::db::{Db, Lock};
use crate::error::{Error, Result};
use crate::event::{Event, Events};
use crate::fetch::fetch;
use crate::files::unescape;
use crate::hooks;
use crate::install;
use crate::journal::{Current, Journal};
use crate::plan;
use crate::repo::Repo;
use crate::root::Root;
use crate::state::State;
use crate::types::{Evr, PkgName, Reason, RelPath};

#[derive(Clone, Debug, PartialEq)]
pub enum Action {
    Fetch {
        name: PkgName,
    },
    Build {
        name: PkgName,
        evr: Evr,
    },
    Install {
        name: PkgName,
        /// The version this replaces.
        from: Option<Evr>,
        to: Evr,
        reason: Reason,
        package: PathBuf,
    },
    Remove {
        name: PkgName,
        evr: Evr,
    },
}

impl fmt::Display for Action {
    fn fmt(&self, f: &mut fmt::Formatter) -> fmt::Result {
        match self {
            Action::Fetch { name } => write!(f, "fetch {name}"),
            Action::Build { name, evr } => write!(f, "build {name} {evr}"),
            Action::Install { name, from, to, .. } => match from {
                None => write!(f, "install {name} {to}"),
                Some(from) if from == to => write!(f, "reinstall {name} {to}"),
                Some(from) if to.compare(from).is_lt() => {
                    write!(f, "downgrade {name} {from} -> {to}")
                }
                Some(from) => write!(f, "upgrade {name} {from} -> {to}"),
            },
            Action::Remove { name, evr } => write!(f, "remove {name} {evr}"),
        }
    }
}

/// A plan, and how to carry it out.
#[derive(Clone, Debug, Default)]
pub struct Transaction {
    pub actions: Vec<Action>,
    /// Patterns of unowned files that may be replaced.
    pub overwrite: Vec<String>,
    /// Delete edited config files instead of keeping them as `.pacsave`.
    pub nosave: bool,
}

struct Runner<'a> {
    root: &'a Root,
    repo: &'a Repo,
    builder: &'a Builder<'a>,
    state: State<'a>,
    journal: Journal,
    sources: BTreeMap<PkgName, Vec<PathBuf>>,
    /// Paths that changed since the hooks last ran.
    touched: BTreeSet<RelPath>,
}

/// Runs a transaction. If it stops partway, packages that were finished stay installed.
pub fn execute(
    transaction: &Transaction,
    builder: &Builder,
    repo: &Repo,
    _lock: &Lock,
    events: &mut Events,
) -> Result<()> {
    let root = builder.root;
    if Journal::read(root)?.is_some() {
        return Err(Error::other(
            "an interrupted run has to be cleaned up first",
        ));
    }
    let mut runner = Runner {
        root,
        repo,
        builder,
        state: State::load(root)?,
        journal: Journal::new(),
        sources: BTreeMap::new(),
        touched: BTreeSet::new(),
    };
    runner.preflight(transaction)?;
    let result = runner.run(transaction, events);
    // Whatever did get installed still needs its hooks, also after an error.
    hooks::run(root, &std::mem::take(&mut runner.touched), events);
    // If a package was caught halfway, the journal is what lets the next run finish it.
    if runner.journal.current.is_none() {
        Journal::delete(root)?;
    }
    result
}

impl Runner<'_> {
    /// Finds file conflicts between packages that exist already, before changing anything.
    fn preflight(&self, transaction: &Transaction) -> Result<()> {
        let mut owners: BTreeMap<RelPath, PkgName> = BTreeMap::new();
        for action in &transaction.actions {
            let Action::Install { package, .. } = action else {
                continue;
            };
            if !package.exists() {
                continue; // still to be built
            }
            let package = Package::open(package)?;
            let overwrite = &transaction.overwrite;
            let checked = install::check(self.root, &self.state, &package, overwrite, false)?;
            for path in checked.files() {
                if let Some(other) = owners.insert(path.clone(), package.info.name.clone())
                    && other != package.info.name
                {
                    return Err(Error::Conflict {
                        name: package.info.name.clone(),
                        conflicts: vec![format!("{path} is also in {other}")],
                    });
                }
            }
        }
        Ok(())
    }

    fn run(&mut self, transaction: &Transaction, events: &mut Events) -> Result<()> {
        let mut queue: VecDeque<Action> = transaction.actions.clone().into();
        while let Some(action) = queue.pop_front() {
            self.journal.remaining = queue.iter().map(Action::to_string).collect();
            match action {
                Action::Fetch { name } => {
                    let paths = fetch(self.root, self.repo.get(&name)?, events)?;
                    self.sources.insert(name, paths);
                }
                Action::Build { name, .. } => self.build(&name, events)?,
                Action::Install {
                    name,
                    reason,
                    package,
                    ..
                } => self.install(&name, &package, reason, &transaction.overwrite, events)?,
                Action::Remove { name, .. } => self.remove(&name, transaction.nosave, events)?,
            }
        }
        Ok(())
    }

    fn build(&mut self, name: &PkgName, events: &mut Events) -> Result<()> {
        if self.builder.is_self_hosted() {
            // The build uses libraries this transaction may have just installed.
            hooks::run(self.root, &std::mem::take(&mut self.touched), events);
        }
        let recipe = self.repo.get(name)?;
        let sources = match self.sources.remove(name) {
            Some(sources) => sources,
            None => fetch(self.root, recipe, events)?,
        };
        self.builder.build(recipe, &sources, events)?;
        Ok(())
    }

    fn install(
        &mut self,
        name: &PkgName,
        path: &Path,
        reason: Reason,
        overwrite: &[String],
        events: &mut Events,
    ) -> Result<()> {
        let package = Package::open(path)?;
        plan::check_conflicts(&package.info, &self.state.installed)?;
        let old = self.state.installed.get(name).map(|m| m.pkg.evr());
        events(Event::Installing {
            name,
            from: old.as_ref(),
            to: &package.info.evr(),
        });
        let checked = install::check(self.root, &self.state, &package, overwrite, false)?;
        let touched = install::install(
            self.root,
            &mut self.state,
            &checked,
            reason,
            &mut self.journal,
            events,
        )?;
        self.touched.extend(touched);
        Ok(())
    }

    fn remove(&mut self, name: &PkgName, nosave: bool, events: &mut Events) -> Result<()> {
        events(Event::Removing { name });
        let touched = remove(
            self.root,
            &mut self.state,
            name,
            nosave,
            &mut self.journal,
            events,
        )?;
        self.touched.extend(touched);
        Ok(())
    }
}

fn remove(
    root: &Root,
    state: &mut State,
    name: &PkgName,
    nosave: bool,
    journal: &mut Journal,
    events: &mut Events,
) -> Result<BTreeSet<RelPath>> {
    let _deferred = crate::signals::defer();
    journal.current = Some(Current::Removing {
        name: name.clone(),
        nosave,
    });
    journal.write(root)?;
    let files = state.files(name)?;
    let backup = match state.installed.get(name) {
        Some(meta) if !nosave => meta.pkg.backup.clone(),
        _ => Vec::new(),
    };
    install::delete_files(root, state, name, &files, &backup, events)?;
    // The database entry goes last, so it's still there to finish the job after a crash.
    state.forget(name)?;
    journal.current = None;
    journal.write(root)?;
    Ok(files.0.into_keys().collect())
}

/// What an interrupted run was doing, if there was one.
pub fn interrupted(root: &Root) -> Result<Option<Journal>> {
    // An unreadable journal is still a sign that something went wrong.
    Journal::read(root)
}

/// Finishes or undoes the package an interrupted run was working on.
pub fn recover(root: &Root, _lock: &Lock, events: &mut Events) -> Result<()> {
    let Some(mut journal) = Journal::read(root)? else {
        return Ok(());
    };
    let open = |path: &str| {
        Package::open(Path::new(path)).map_err(|e| {
            Error::other(format!(
                "can't finish the interrupted install: {e}\nPut the package file back, or check \
                 the damage with -Qk and delete {}",
                root.journal().display()
            ))
        })
    };
    let mut state = State::load(root)?;
    let mut touched = BTreeSet::new();
    match journal.current.take() {
        None => {}
        Some(Current::Staging {
            package, new_dirs, ..
        }) => {
            let dirs: Result<Vec<RelPath>, String> = new_dirs
                .iter()
                .map(|d| RelPath::new(unescape(d)?))
                .collect();
            let dirs = dirs.map_err(|e| Error::invalid(root.journal(), e))?;
            install::undo_staging(root, &open(&package)?, &dirs)?;
        }
        Some(Current::Installing {
            package, reason, ..
        }) => {
            // Installing it again gets to the same place, however far it came.
            let package = open(&package)?;
            let checked = install::check(root, &state, &package, &[], true)?;
            touched = install::install(root, &mut state, &checked, reason, &mut journal, events)?;
        }
        Some(Current::Removing { name, nosave }) => {
            // If the entry is gone, the removal was complete.
            if Db::new(root).get(&name)?.is_some() {
                touched = remove(root, &mut state, &name, nosave, &mut journal, events)?;
            }
        }
    }
    hooks::run(root, &touched, events);
    Journal::delete(root)
}
