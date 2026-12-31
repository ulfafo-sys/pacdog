//! Turns "install X" or "upgrade everything" into an ordered list of packages, dependencies first.
//! Pure: it looks at recipes and at what's installed, and touches nothing.

use std::collections::{BTreeMap, BTreeSet};

use crate::config::Config;
use crate::db::Installed;
use crate::error::{Error, Result};
use crate::plan::{Identity, clash};
use crate::recipe::Recipe;
use crate::repo::Repo;
use crate::types::{Evr, PkgName, Reason};

#[derive(Clone, Debug, Default)]
pub struct Request {
    pub targets: Vec<PkgName>,
    /// Also upgrade everything that's outdated.
    pub upgrade: bool,
    /// Skip targets that are up to date instead of reinstalling them.
    pub needed: bool,
    /// The reason to record for the targets.
    pub reason: Option<Reason>,
    /// Installed packages that have to be built again because a library they use is gone.
    pub broken: BTreeSet<PkgName>,
}

pub struct Facts<'a> {
    pub repo: &'a Repo,
    pub config: &'a Config,
    pub installed: &'a Installed,
    /// Whether builds use the system being managed. If they use another one, build dependencies
    /// are that system's business.
    pub self_hosted: bool,
    /// Whether a usable package has already been built from this recipe.
    pub cached: &'a dyn Fn(&Recipe) -> bool,
}

#[derive(Clone, Debug, PartialEq)]
pub struct Step {
    pub name: PkgName,
    pub from: Option<Evr>,
    pub to: Evr,
    pub reason: Reason,
    /// Whether it has to be built, or can come from the cache.
    pub build: bool,
}

#[derive(Debug, Default)]
pub struct Resolution {
    pub steps: Vec<Step>,
    pub warnings: Vec<String>,
}

pub fn resolve(request: &Request, facts: &Facts) -> Result<Resolution> {
    let mut resolver = Resolver {
        request,
        facts,
        targets: BTreeSet::new(),
        visited: BTreeSet::new(),
        edges: Vec::new(),
        out: Resolution::default(),
    };
    for target in &request.targets {
        let name = resolver.pick(target)?;
        let name = name.ok_or_else(|| Error::NoRecipe(target.clone()))?;
        resolver.targets.insert(name);
    }
    // pacdog goes first, so that everything else is handled by the new version's rules next time
    // even if a later package fails.
    let pacdog: Option<PkgName> = "pacdog".parse().ok();
    for name in pacdog.iter().chain(facts.installed.keys()) {
        let wanted = request.upgrade || request.broken.contains(name);
        if wanted && facts.installed.contains_key(name) {
            resolver.visit(name)?;
        }
    }
    for name in resolver.targets.clone() {
        resolver.visit(&name)?;
    }
    resolver.check_conflicts()?;
    let mut out = resolver.out;
    out.steps = order(out.steps, resolver.edges)?;
    Ok(out)
}

/// Why one package should come after another, most important first.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
enum Need {
    /// It can't be built before: it needs the other one, and that isn't installed at all.
    Must,
    /// It needs the other one at run time. An installed version can stand in, but then the package
    /// is built for that version: Python modules would end up in the old Python's directory.
    Runtime,
    /// It's built with the other one. An installed version is nearly always as good.
    Build,
}

struct Edge {
    from: PkgName,
    to: PkgName,
    need: Need,
}

/// Sorts the steps so that everything comes after what it needs. Packages can need each other in a
/// circle, so the less important edges give way to the more important ones.
fn order(steps: Vec<Step>, mut edges: Vec<Edge>) -> Result<Vec<Step>> {
    let index: BTreeMap<&PkgName, usize> = steps
        .iter()
        .enumerate()
        .map(|(i, s)| (&s.name, i))
        .collect();
    let mut needs: Vec<Vec<usize>> = vec![Vec::new(); steps.len()];
    edges.sort_by_key(|e| e.need);
    for edge in &edges {
        // Packages that nothing happens to don't matter here.
        let (Some(&from), Some(&to)) = (index.get(&edge.from), index.get(&edge.to)) else {
            continue;
        };
        match path(&needs, to, from) {
            None => needs[from].push(to),
            Some(back) if edge.need == Need::Must => {
                let names: Vec<&str> = [from]
                    .iter()
                    .chain(&back)
                    .map(|&i| steps[i].name.as_str())
                    .collect();
                return Err(Error::other(format!(
                    "these packages need each other: {}. Turning off an option of one of them may \
                     help, or listing one in build.provided if the system already has it",
                    names.join(" -> ")
                )));
            }
            Some(_) => {}
        }
    }
    let mut sorted = Vec::new();
    let mut seen = vec![false; steps.len()];
    for i in 0..steps.len() {
        place(i, &needs, &mut seen, &mut sorted);
    }
    let mut steps: Vec<Option<Step>> = steps.into_iter().map(Some).collect();
    Ok(sorted.iter().filter_map(|&i| steps[i].take()).collect())
}

/// Adds a step to the list, after everything it needs. There are no circles left at this point.
fn place(step: usize, needs: &[Vec<usize>], seen: &mut [bool], sorted: &mut Vec<usize>) {
    if !std::mem::replace(&mut seen[step], true) {
        for &need in &needs[step] {
            place(need, needs, seen, sorted);
        }
        sorted.push(step);
    }
}

/// A way to get from one step to another by following needs, with both ends.
fn path(needs: &[Vec<usize>], from: usize, to: usize) -> Option<Vec<usize>> {
    let mut came_from: Vec<Option<usize>> = vec![None; needs.len()];
    let mut queue = vec![from];
    while let Some(at) = queue.pop() {
        if at == to {
            let mut path = vec![to];
            while path[path.len() - 1] != from {
                path.push(came_from[path[path.len() - 1]]?);
            }
            path.reverse();
            return Some(path);
        }
        for &next in &needs[at] {
            if next != from && came_from[next].is_none() {
                came_from[next] = Some(at);
                queue.push(next);
            }
        }
    }
    None
}

struct Resolver<'a> {
    request: &'a Request,
    facts: &'a Facts<'a>,
    targets: BTreeSet<PkgName>,
    visited: BTreeSet<PkgName>,
    edges: Vec<Edge>,
    out: Resolution,
}

impl Resolver<'_> {
    fn visit(&mut self, name: &PkgName) -> Result<()> {
        if !self.visited.insert(name.clone()) {
            return Ok(());
        }
        let Some(mut step) = self.step(name)? else {
            return Ok(());
        };
        let recipe = self.facts.repo.get(name)?;
        let options = self.facts.config.options_for(recipe)?;
        step.build |= !(self.facts.cached)(recipe);
        let builds_here = step.build && self.facts.self_hosted;
        let mut deps = BTreeMap::new();
        if builds_here {
            let build_deps = recipe.build_deps(&options).into_iter();
            deps.extend(build_deps.map(|d| (d, Need::Build)));
        }
        let runtime_deps = recipe.runtime_deps(&options).into_iter();
        deps.extend(runtime_deps.map(|d| (d, Need::Runtime)));

        for (dep, need) in deps {
            match self.pick(&dep)? {
                Some(package) => {
                    let missing = !self.facts.installed.contains_key(&package);
                    self.edges.push(Edge {
                        from: name.clone(),
                        to: package.clone(),
                        need: if builds_here && missing {
                            Need::Must
                        } else {
                            need
                        },
                    });
                    self.visit(&package)?;
                }
                None => {
                    // Say what's wrong with the recipe, if it exists but doesn't parse.
                    self.facts.repo.get(&dep).map(drop).or_else(|e| match e {
                        Error::NoRecipe(_) if self.is_satisfied(&dep) => Ok(()),
                        Error::NoRecipe(_) => Err(Error::other(format!(
                            "{name} needs '{dep}', and there's no recipe for it"
                        ))),
                        e if self.is_satisfied(&dep) => {
                            self.out.warnings.push(e.to_string());
                            Ok(())
                        }
                        e => Err(e),
                    })?;
                }
            }
        }
        self.out.steps.push(step);
        Ok(())
    }

    /// What has to happen to a package, or `None` if it's fine the way it is. `build` is only set
    /// if a cached package won't do.
    fn step(&mut self, name: &PkgName) -> Result<Option<Step>> {
        let explicit = self.targets.contains(name);
        let broken = self.request.broken.contains(name);
        let asked = if explicit {
            Some(self.request.reason.unwrap_or(Reason::Explicit))
        } else {
            None
        };
        let Some(meta) = self.facts.installed.get(name) else {
            return Ok(Some(Step {
                name: name.clone(),
                from: None,
                to: self.facts.repo.get(name)?.evr(),
                reason: asked.unwrap_or(Reason::Dependency),
                build: false,
            }));
        };
        let from = meta.pkg.evr();
        let recipe = match self.facts.repo.get(name) {
            Ok(recipe) => recipe,
            // Installed from a recipe that's gone since. It stays the way it is.
            Err(Error::NoRecipe(_)) if !explicit => {
                if broken {
                    let msg = format!("{name} needs a rebuild, and there's no recipe for it");
                    self.out.warnings.push(msg);
                }
                return Ok(None);
            }
            Err(e) if explicit => return Err(e),
            Err(e) => {
                self.out.warnings.push(e.to_string());
                return Ok(None);
            }
        };
        let to = recipe.evr();
        let order = to.compare(&from);
        let options = self.facts.config.options_for(recipe)?;
        let changed = order.is_ne() || meta.pkg.options_differ(&options);

        if !explicit && order.is_lt() {
            let msg = format!("{name}: {from} is installed, but the recipe is older ({to})");
            self.out.warnings.push(msg);
            return Ok(None);
        }
        if !explicit && changed && self.facts.config.hold.contains(name) {
            let why = if broken {
                ", but it needs a rebuild now"
            } else {
                ""
            };
            let msg = format!("{name} is held at {from}{why}; -S {name} upgrades it to {to}");
            self.out.warnings.push(msg);
            return Ok(None);
        }
        let reinstall = explicit && !self.request.needed;
        Ok((changed || broken || reinstall).then(|| Step {
            name: name.clone(),
            from: Some(from),
            to,
            reason: asked.unwrap_or(meta.reason),
            build: broken,
        }))
    }

    /// Whether a dependency can be left alone when there's no recipe for it.
    fn is_satisfied(&self, dep: &PkgName) -> bool {
        self.facts.config.build.provided.contains(dep)
            || self.facts.installed.values().any(|m| m.pkg.answers_to(dep))
    }

    /// The package to use for a name, which may be virtual. `None` if no recipe has it, or if
    /// it's declared as provided by the system.
    fn pick(&self, name: &PkgName) -> Result<Option<PkgName>> {
        let repo = self.facts.repo;
        let mut installed = self.facts.installed.values();
        if let Some(meta) = installed.find(|m| m.pkg.answers_to(name)) {
            return Ok(repo.recipes.get(&meta.pkg.name).map(|r| r.name.clone()));
        }
        if self.facts.config.build.provided.contains(name) && !self.targets.contains(name) {
            let asked_for = self.request.targets.contains(name);
            if !asked_for {
                return Ok(None);
            }
        }
        if repo.recipes.contains_key(name) {
            return Ok(Some(name.clone()));
        }
        let providers: Vec<&PkgName> = repo.providers(name).map(|r| &r.name).collect();
        let preferred = self.facts.config.prefer.get(name);
        let planned = |p: &&&PkgName| self.targets.contains(**p) || self.visited.contains(**p);
        let choice = match &providers[..] {
            [] => return Ok(None),
            [only] => Some(*only),
            many => many
                .iter()
                .find(|p| preferred == Some(**p))
                .or_else(|| many.iter().find(planned))
                .copied(),
        };
        choice.cloned().map(Some).ok_or_else(|| {
            let names: Vec<&str> = providers.iter().map(|p| p.as_str()).collect();
            Error::other(format!(
                "several packages provide '{name}': {}. Install one of them first, or choose one \
                 in the config:\n  [prefer]\n  {name} = \"{}\"",
                names.join(", "),
                names[0]
            ))
        })
    }

    fn check_conflicts(&self) -> Result<()> {
        let mut after: BTreeMap<&PkgName, Identity> = self
            .facts
            .installed
            .values()
            .map(|m| (&m.pkg.name, Identity::from(&m.pkg)))
            .collect();
        let mut planned = Vec::new();
        for step in &self.out.steps {
            let recipe = self.facts.repo.get(&step.name)?;
            after.insert(&recipe.name, Identity::from(recipe));
            planned.push(Identity::from(recipe));
        }
        for package in planned {
            clash(package, after.values().copied())?;
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::meta::tests::meta;
    use std::path::Path;

    #[derive(Default)]
    struct World {
        repo: Repo,
        installed: Installed,
        config: Config,
        cached: BTreeSet<PkgName>,
        foreign_buildroot: bool,
    }

    impl World {
        /// Each line is `name version: deps / makedeps`.
        fn new(recipes: &[&str]) -> Self {
            let mut world = World::default();
            for line in recipes {
                let (head, deps) = line.split_once(':').unwrap();
                let (deps, makedeps) = deps.split_once('/').unwrap_or((deps, ""));
                let (name, version) = head.split_once(' ').unwrap();
                let list = |s: &str| {
                    s.split_whitespace()
                        .map(|d| format!("'{d}'"))
                        .collect::<Vec<_>>()
                        .join(",")
                };
                world.recipe(
                    name,
                    version,
                    &format!("deps=[{}]\nmakedeps=[{}]", list(deps), list(makedeps)),
                );
            }
            world
        }

        fn recipe(&mut self, name: &str, version: &str, extra: &str) {
            let text = format!("name='{name}'\nversion='{version}'\nsummary=''\n{extra}");
            let recipe = Recipe::parse(&text, &Path::new("/r").join(name)).unwrap();
            self.repo.recipes.insert(recipe.name.clone(), recipe);
        }

        fn install(mut self, packages: &str) -> Self {
            for package in packages.split(' ') {
                let (name, version) = package.split_once('=').unwrap();
                let mut m = meta(name, version);
                if let Some(recipe) = self.repo.recipes.get(name) {
                    m.pkg.deps = recipe.deps.clone();
                    m.pkg.provides = recipe.provides.clone();
                    m.pkg.options = self.config.options_for(recipe).unwrap();
                }
                self.installed.insert(m.pkg.name.clone(), m);
            }
            self
        }

        fn run(&self, request: Request) -> Result<Resolution, String> {
            let facts = Facts {
                repo: &self.repo,
                config: &self.config,
                installed: &self.installed,
                self_hosted: !self.foreign_buildroot,
                cached: &|r| self.cached.contains(&r.name),
            };
            resolve(&request, &facts).map_err(|e| e.to_string())
        }

        fn sync(&self, targets: &str) -> Result<String, String> {
            Ok(names(&self.run(want(targets))?))
        }

        fn upgrade(&self) -> Resolution {
            self.run(Request {
                upgrade: true,
                ..Default::default()
            })
            .unwrap()
        }
    }

    fn want(targets: &str) -> Request {
        Request {
            targets: targets
                .split_whitespace()
                .map(|t| t.parse().unwrap())
                .collect(),
            ..Default::default()
        }
    }

    fn names(r: &Resolution) -> String {
        r.steps
            .iter()
            .map(|s| s.name.as_str())
            .collect::<Vec<_>>()
            .join(" ")
    }

    #[test]
    fn chains_and_diamonds() {
        let w = World::new(&[
            "top 1: a b",
            "a 1: base",
            "b 1: base / tool",
            "base 1:",
            "tool 1:",
            "z 1:",
        ]);
        assert_eq!(w.sync("top").unwrap(), "base a tool b top");
        let steps = w.run(want("top")).unwrap().steps;
        assert!(steps.iter().all(|s| s.build && s.from.is_none()));
        let reasons: Vec<Reason> = steps.iter().map(|s| s.reason).collect();
        assert_eq!(reasons[..4], [Reason::Dependency; 4]);
        assert_eq!(reasons[4], Reason::Explicit);
        assert!(w.sync("nope").unwrap_err().contains("no recipe for 'nope'"));
    }

    #[test]
    fn missing_dependency() {
        let mut w = World::new(&["app 1: ghost"]);
        assert!(w.sync("app").unwrap_err().contains("app needs 'ghost'"));
        w.config.build.provided.insert("ghost".parse().unwrap());
        assert_eq!(w.sync("app").unwrap(), "app");
    }

    #[test]
    fn cycles() {
        let w = World::new(&["x 1: a", "a 1: b", "b 1: c", "c 1: a"]);
        let err = w.sync("x").unwrap_err();
        assert!(err.contains("c -> a -> b -> c."), "{err}");
        // With an older version installed, that one can be used for building.
        let w = w.install("a=0.9 b=0.9 c=0.9");
        assert_eq!(names(&w.upgrade()), "c b a");
        let mut w = World::new(&["a 1: b", "b 1: a"]);
        w.foreign_buildroot = true;
        assert_eq!(w.sync("a").unwrap(), "b a");
    }

    #[test]
    fn runtime_dependencies_decide_the_order() {
        // As in LFS 13.1: systemd is built with jinja2, which needs python, which needs util-linux,
        // which needs systemd. The modules have to be built for the new python.
        let w = World::new(&[
            "dbus 2: systemd / meson",
            "jinja2 2: python / setuptools",
            "meson 2: python / setuptools",
            "python 2: util-linux",
            "setuptools 2: python / wheel",
            "systemd 2: util-linux / jinja2 meson",
            "util-linux 2: systemd / meson",
            "wheel 2: python",
        ])
        .install("dbus=1 jinja2=1 meson=1 python=1 setuptools=1 systemd=1 util-linux=1 wheel=1");
        let order = names(&w.upgrade());
        let at = |name| order.split(' ').position(|n| n == name).unwrap();
        for (first, then) in [
            ("util-linux", "python"),
            ("python", "wheel"),
            ("wheel", "setuptools"),
            ("setuptools", "jinja2"),
            ("setuptools", "meson"),
            ("meson", "dbus"),
        ] {
            assert!(at(first) < at(then), "{first} before {then}: {order}");
        }
        // lib can't be built without new. That one can be built with the old tool.
        let w =
            World::new(&["new 1: / tool", "tool 2: lib", "lib 2: / new"]).install("tool=1 lib=1");
        assert_eq!(w.sync("new").unwrap(), "new lib tool");
    }

    #[test]
    fn build_dependencies() {
        let mut w = World::new(&["app 1: lib / cmake", "lib 1:", "cmake 1:"]);
        assert_eq!(w.sync("app").unwrap(), "cmake lib app");
        // Nothing to build, so nothing to build it with.
        w.cached.insert("app".parse().unwrap());
        assert_eq!(w.sync("app").unwrap(), "lib app");
        assert!(!w.run(want("app")).unwrap().steps[1].build);
        w.cached.clear();
        w.foreign_buildroot = true;
        assert_eq!(w.sync("app").unwrap(), "lib app");
    }

    #[test]
    fn installed_packages() {
        let w = World::new(&["app 1: lib", "lib 2:"]).install("lib=2 app=1");
        assert_eq!(w.sync("app").unwrap(), "app"); // named, so reinstalled
        let needed = Request {
            needed: true,
            ..want("app")
        };
        assert_eq!(names(&w.run(needed).unwrap()), "");
        assert!(w.upgrade().steps.is_empty());
        // Dependencies that are outdated come along.
        let w = World::new(&["app 1: lib", "lib 2:"]).install("lib=1");
        assert_eq!(w.sync("app").unwrap(), "lib app");
    }

    #[test]
    fn upgrades() {
        let w = World::new(&["app 2: lib", "lib 2:", "same 1:", "old 1:"])
            .install("app=1 lib=1 same=1 old=3 foreign=1");
        let r = w.upgrade();
        assert_eq!(names(&r), "lib app");
        assert_eq!(r.steps[0].from.as_ref().unwrap().to_string(), "1-1");
        assert_eq!(r.warnings.len(), 1);
        assert!(r.warnings[0].contains("old: 3-1 is installed, but the recipe is older"));
        // Asking for it by name is a downgrade.
        assert_eq!(w.sync("old").unwrap(), "old");
    }

    #[test]
    fn reasons_survive_upgrades() {
        let mut w = World::new(&["a 2:"]).install("a=1");
        w.installed.get_mut("a").unwrap().reason = Reason::Dependency;
        assert_eq!(w.upgrade().steps[0].reason, Reason::Dependency);
        assert_eq!(w.run(want("a")).unwrap().steps[0].reason, Reason::Explicit);
        let asdeps = Request {
            reason: Some(Reason::Dependency),
            ..want("a")
        };
        assert_eq!(w.run(asdeps).unwrap().steps[0].reason, Reason::Dependency);
    }

    #[test]
    fn holds() {
        let w = World::new(&["glibc 2:", "app 2: glibc"]).install("glibc=1 app=1");
        let r = w.upgrade();
        assert_eq!(names(&r), "app");
        assert!(
            r.warnings[0].contains("glibc is held at 1-1"),
            "{:?}",
            r.warnings
        );
        assert_eq!(w.sync("glibc").unwrap(), "glibc");
    }

    #[test]
    fn changed_options_mean_a_rebuild() {
        let mut w = World::default();
        w.recipe("x", "1", "[options.a]\n[options.tests]");
        let mut w = w.install("x=1");
        assert!(w.upgrade().steps.is_empty());
        w.config.options.insert("tests".into(), true);
        assert!(w.upgrade().steps.is_empty());
        w.config.options.insert("a".into(), true);
        assert_eq!(names(&w.upgrade()), "x");
    }

    #[test]
    fn broken_packages_ignore_the_cache() {
        let mut w = World::new(&["app 1: lib", "lib 1:"]).install("app=1 lib=1");
        w.cached.insert("app".parse().unwrap());
        let broken = Request {
            broken: ["app".parse().unwrap()].into(),
            ..Default::default()
        };
        let steps = w.run(broken).unwrap().steps;
        assert_eq!(steps.len(), 1);
        assert!(steps[0].build);
    }

    #[test]
    fn virtual_packages() {
        let mut w = World::new(&["app 1: sh"]);
        w.recipe("bash", "1", "provides=['sh']");
        assert_eq!(w.sync("app").unwrap(), "bash app");
        w.recipe("dash", "1", "provides=['sh']");
        let err = w.sync("app").unwrap_err();
        assert!(
            err.contains("several packages provide 'sh': bash, dash"),
            "{err}"
        );
        assert_eq!(w.sync("app dash").unwrap(), "dash app");
        w.config
            .prefer
            .insert("sh".parse().unwrap(), "dash".parse().unwrap());
        assert_eq!(w.sync("app").unwrap(), "dash app");
        let w = w.install("bash=1");
        assert_eq!(w.sync("app").unwrap(), "app");
    }

    #[test]
    fn conflicts() {
        let mut w = World::new(&["a 1:"]);
        w.recipe("b", "1", "conflicts=['a']");
        assert!(
            w.sync("a b")
                .unwrap_err()
                .contains("can't be installed together")
        );
        assert!(w.install("a=1").sync("b").is_err());
    }
}
