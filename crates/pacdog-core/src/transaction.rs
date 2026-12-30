//! Carries out a plan.

use std::collections::{BTreeMap, BTreeSet, VecDeque};
use std::fmt;
use std::path::{Path, PathBuf};

use crate::archive::{self, Package};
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
use crate::recipe::Recipe;
use crate::repo::Repo;
use crate::resolve::{Facts, Request, resolve};
use crate::root::Root;
use crate::sonames;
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
    /// Packages that don't need another look: broken before we started, or rebuilt since.
    settled: BTreeSet<PkgName>,
}

/// What `-S` and `-Su` are going to do.
#[derive(Debug, Default)]
pub struct SyncPlan {
    pub actions: Vec<Action>,
    pub warnings: Vec<String>,
}

/// Plans installing or upgrading from recipes. `force_build` builds the targets even if there are
/// packages for them in the cache.
pub fn plan_sync(
    builder: &Builder,
    repo: &Repo,
    state: &State,
    request: &Request,
    force_build: bool,
) -> Result<SyncPlan> {
    let on_disk = |s: &str| state.is_library_on_disk(s);
    let cached = |recipe: &Recipe| {
        if force_build && request.targets.contains(&recipe.name) {
            return false;
        }
        // A package from before a library was replaced would be broken from the start.
        builder
            .cached(recipe)
            .ok()
            .flatten()
            .is_some_and(|p| sonames::stale(&p.info, &state.installed, on_disk).is_empty())
    };
    let facts = Facts {
        repo,
        config: builder.config,
        installed: &state.installed,
        self_hosted: builder.is_self_hosted(),
        cached: &cached,
    };
    let resolution = resolve(request, &facts)?;
    let mut fetches = Vec::new();
    let mut rest = Vec::new();
    for step in resolution.steps {
        if step.build {
            let missing = builder.missing_deps(repo.get(&step.name)?)?;
            if !facts.self_hosted && !missing.is_empty() {
                let names: Vec<&str> = missing.iter().map(|n| n.as_str()).collect();
                return Err(Error::other(format!(
                    "{} needs packages that aren't installed in the build root {}: {}",
                    step.name,
                    builder.buildroot.display(),
                    names.join(", ")
                )));
            }
            fetches.push(Action::Fetch {
                name: step.name.clone(),
            });
            rest.push(Action::Build {
                name: step.name.clone(),
                evr: step.to.clone(),
            });
        }
        let file = archive::file_name(&step.name, &step.to);
        rest.push(Action::Install {
            package: builder.root.packages().join(file),
            name: step.name,
            from: step.from,
            to: step.to,
            reason: step.reason,
        });
    }
    // Everything is fetched before the first build, so a dead link shows up right away.
    fetches.extend(rest);
    Ok(SyncPlan {
        actions: fetches,
        warnings: resolution.warnings,
    })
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
        settled: BTreeSet::new(),
    };
    runner.settled = runner.broken().into_keys().collect();
    runner.preflight(transaction)?;
    let result = runner
        .run(transaction, events)
        .and_then(|()| runner.release_libraries(events));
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
        let mut to_build = BTreeSet::new();
        for action in &transaction.actions {
            let (name, package) = match action {
                Action::Install { name, package, .. } => (name, package),
                Action::Build { name, .. } => {
                    to_build.insert(name);
                    continue;
                }
                _ => continue,
            };
            if to_build.contains(name) {
                continue; // whatever is in the cache is about to be replaced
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
                } => {
                    self.install(&name, &package, reason, &transaction.overwrite, events)?;
                    self.rebuild_broken(&mut queue, events)?;
                }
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
        let package = self.builder.build(recipe, &sources, events)?;
        let on_disk = |s: &str| self.state.is_library_on_disk(s);
        for problem in sonames::undeclared(&package.info, &self.state.installed, on_disk) {
            events(Event::Warning(problem));
        }
        Ok(())
    }

    fn broken(&self) -> BTreeMap<PkgName, Vec<String>> {
        let on_disk = |s: &str| self.state.is_library_on_disk(s);
        sonames::broken(&self.state.installed, on_disk)
    }

    /// If the last install replaced a library with an incompatible version, puts rebuilds of its
    /// users at the front of the queue. Until a package has been built there's no way to know
    /// this, so it can't be part of the plan.
    fn rebuild_broken(&mut self, queue: &mut VecDeque<Action>, events: &mut Events) -> Result<()> {
        let mut broken = self.broken();
        let pending = |queue: &VecDeque<Action>, name: &PkgName| {
            let is_it = |a: &Action| matches!(a, Action::Build { name: n, .. } if n == name);
            queue.iter().any(is_it)
        };
        // Whatever will be built later in this transaction is fine.
        broken.retain(|name, _| !self.settled.contains(name) && !pending(queue, name));
        if broken.is_empty() {
            return Ok(());
        }
        for (name, libraries) in &broken {
            let libraries = libraries.join(", ");
            events(Event::Note(format!(
                "{name} has to be rebuilt: {libraries} was replaced"
            )));
        }
        self.settled.extend(broken.keys().cloned());
        if self.repo.recipes.is_empty() {
            events(Event::Warning(
                "there are no recipes to rebuild them from; run -Syu".into(),
            ));
            return Ok(());
        }
        let request = Request {
            broken: broken.into_keys().collect(),
            ..Request::default()
        };
        let plan = plan_sync(self.builder, self.repo, &self.state, &request, false)?;
        for warning in plan.warnings {
            events(Event::Warning(warning));
        }
        for action in plan.actions.into_iter().rev() {
            queue.retain(|later| later != &action);
            queue.push_front(action);
        }
        Ok(())
    }

    /// Deletes old libraries that were kept for packages that have been rebuilt by now.
    fn release_libraries(&mut self, events: &mut Events) -> Result<()> {
        for path in self.state.release()? {
            events(Event::Note(format!(
                "deleting {path}, nothing uses it anymore"
            )));
            crate::fsutil::remove_any(&self.root.path(&path))?;
            self.touched.insert(path);
        }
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
