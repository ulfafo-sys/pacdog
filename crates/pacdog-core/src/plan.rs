//! Decides what to do, without doing it. Everything here is a pure function of what's installed
//! and what the recipes say.

use std::collections::BTreeSet;

use crate::archive::Package;
use crate::check::required_by;
use crate::db::Installed;
use crate::error::{Error, Result};
use crate::meta::{Meta, PkgInfo};
use crate::recipe::Recipe;
use crate::transaction::Action;
use crate::types::{PkgName, Reason};

/// `-R`: which packages go, dependents before what they depend on.
pub fn remove(
    installed: &Installed,
    targets: &[PkgName],
    recursive: bool,
    cascade: bool,
) -> Result<Vec<Action>> {
    let mut left = installed.clone();
    let mut gone: Vec<Meta> = Vec::new();
    for target in targets {
        if !installed.contains_key(target) {
            return Err(Error::NotInstalled(target.clone()));
        }
        gone.extend(left.remove(target));
    }

    // Everything that needs something that's going.
    let mut i = 0;
    let mut broken = Vec::new();
    while i < gone.len() {
        let info = gone[i].pkg.clone();
        for name in required_by(&info, &left) {
            if cascade {
                gone.extend(left.remove(&name));
            } else {
                broken.push(format!("{name} needs {}", info.name));
            }
        }
        i += 1;
    }
    if !broken.is_empty() {
        return Err(Error::other(format!(
            "that would break installed packages (-c removes them too):\n  {}",
            broken.join("\n  ")
        )));
    }

    // Dependencies that were only there for what's going. Each round can free up more of them.
    let mut searching = recursive;
    while searching {
        let was_needed = |m: &Meta| {
            let mut deps = gone.iter().flat_map(|g| &g.pkg.deps);
            deps.any(|d| m.pkg.answers_to(d))
        };
        let unneeded: Vec<PkgName> = left
            .values()
            .filter(|m| m.reason == Reason::Dependency && was_needed(m))
            .filter(|m| required_by(&m.pkg, &left).is_empty())
            .map(|m| m.pkg.name.clone())
            .collect();
        searching = !unneeded.is_empty();
        for name in unneeded {
            gone.extend(left.remove(&name));
        }
    }

    // Dependents first. If packages need each other, any order will do.
    let mut actions = Vec::new();
    let mut waiting: Installed = gone.into_iter().map(|m| (m.pkg.name.clone(), m)).collect();
    while !waiting.is_empty() {
        let free = waiting
            .values()
            .find(|m| required_by(&m.pkg, &waiting).is_empty())
            .or(waiting.values().next())
            .map(|m| m.pkg.name.clone());
        if let Some(meta) = free.and_then(|name| waiting.remove(&name)) {
            actions.push(Action::Remove {
                evr: meta.pkg.evr(),
                name: meta.pkg.name,
            });
        }
    }
    Ok(actions)
}

/// `-U`: install package files.
pub fn install_files(
    installed: &Installed,
    packages: &[Package],
    needed: bool,
    reason: Option<Reason>,
    provided: &BTreeSet<PkgName>,
) -> Result<Vec<Action>> {
    let mut names = BTreeSet::new();
    let mut after = installed.clone();
    let mut actions = Vec::new();
    for package in packages {
        let info = &package.info;
        if !names.insert(&info.name) {
            return Err(Error::other(format!("{} was given twice", info.name)));
        }
        let old = installed.get(&info.name);
        if needed && old.is_some_and(|o| o.pkg.evr() == info.evr()) {
            continue;
        }
        let reason = reason.or(old.map(|o| o.reason)).unwrap_or(Reason::Explicit);
        let meta = Meta {
            pkg: info.clone(),
            reason,
            installed: info.built,
        };
        after.insert(info.name.clone(), meta);
        actions.push(Action::Install {
            name: info.name.clone(),
            from: old.map(|o| o.pkg.evr()),
            to: info.evr(),
            reason,
            package: package.path.clone(),
        });
    }
    for package in packages {
        check_deps(&package.info, &after, provided)?;
        check_conflicts(&package.info, &after)?;
    }
    Ok(actions)
}

/// Whether everything `info` depends on is there.
fn check_deps(info: &PkgInfo, after: &Installed, provided: &BTreeSet<PkgName>) -> Result<()> {
    let missing: Vec<&str> = info
        .deps
        .iter()
        .filter(|d| !provided.contains(*d) && !after.values().any(|m| m.pkg.answers_to(d)))
        .map(|d| d.as_str())
        .collect();
    if missing.is_empty() {
        return Ok(());
    }
    Err(Error::other(format!(
        "{} needs packages that aren't installed: {}",
        info.name,
        missing.join(", ")
    )))
}

/// What decides whether two packages get along.
#[derive(Clone, Copy)]
pub struct Identity<'a> {
    pub name: &'a PkgName,
    pub provides: &'a [PkgName],
    pub conflicts: &'a [PkgName],
}

impl<'a> From<&'a PkgInfo> for Identity<'a> {
    fn from(p: &'a PkgInfo) -> Self {
        Identity {
            name: &p.name,
            provides: &p.provides,
            conflicts: &p.conflicts,
        }
    }
}

impl<'a> From<&'a Recipe> for Identity<'a> {
    fn from(r: &'a Recipe) -> Self {
        Identity {
            name: &r.name,
            provides: &r.provides,
            conflicts: &r.conflicts,
        }
    }
}

impl Identity<'_> {
    fn rules_out(&self, other: &Identity) -> bool {
        let mut conflicts = self.conflicts.iter();
        conflicts.any(|c| c == other.name || other.provides.contains(c))
    }
}

/// Checks that `package` can live next to the others. A conflict declared by either side counts.
pub fn clash<'a>(package: Identity, others: impl Iterator<Item = Identity<'a>>) -> Result<()> {
    for other in others.filter(|o| o.name != package.name) {
        if package.rules_out(&other) || other.rules_out(&package) {
            return Err(Error::other(format!(
                "{} and {} can't be installed together",
                package.name, other.name
            )));
        }
    }
    Ok(())
}

pub fn check_conflicts(info: &PkgInfo, installed: &Installed) -> Result<()> {
    clash(info.into(), installed.values().map(|m| (&m.pkg).into()))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::meta::tests::meta;

    /// Each line is `name: deps`, and a `*` marks packages installed as a dependency.
    fn system(lines: &[&str]) -> Installed {
        let parse = |line: &&str| {
            let (name, deps) = line.split_once(':').unwrap();
            let mut m = meta(name.trim_end_matches('*'), "1");
            m.pkg.deps = deps
                .split_whitespace()
                .map(|d| d.parse().unwrap())
                .collect();
            if name.ends_with('*') {
                m.reason = Reason::Dependency;
            }
            (m.pkg.name.clone(), m)
        };
        lines.iter().map(parse).collect()
    }

    fn removed(
        sys: &Installed,
        targets: &str,
        recursive: bool,
        cascade: bool,
    ) -> Result<String, String> {
        let targets: Vec<PkgName> = targets.split(' ').map(|t| t.parse().unwrap()).collect();
        let actions = remove(sys, &targets, recursive, cascade).map_err(|e| e.to_string())?;
        let names = actions.iter().map(|a| match a {
            Action::Remove { name, .. } => name.to_string(),
            other => panic!("{other:?}"),
        });
        Ok(names.collect::<Vec<_>>().join(" "))
    }

    #[test]
    fn removing() {
        let sys = system(&["app: lib", "lib*: base", "base*:", "other: base", "loner*:"]);
        assert!(
            removed(&sys, "lib", false, false)
                .unwrap_err()
                .contains("app needs lib")
        );
        assert_eq!(removed(&sys, "app lib", false, false).unwrap(), "app lib");
        assert_eq!(removed(&sys, "lib", false, true).unwrap(), "app lib");
        // base stays: `other` still needs it. So does loner, which has nothing to do with app.
        assert_eq!(removed(&sys, "app", true, false).unwrap(), "app lib");
        assert_eq!(
            removed(&sys, "app other", true, false).unwrap(),
            "app lib other base"
        );
        assert_eq!(
            removed(&sys, "base", false, true).unwrap(),
            "app lib other base"
        );
        assert!(
            removed(&sys, "nope", false, false)
                .unwrap_err()
                .contains("not installed")
        );
    }

    #[test]
    fn removing_a_diamond_and_a_cycle() {
        let sys = system(&["top: a b", "a*: base", "b*: base", "base*:"]);
        assert_eq!(removed(&sys, "top", true, false).unwrap(), "top a b base");
        let sys = system(&["x: y", "y: x"]);
        assert!(removed(&sys, "x", false, false).is_err());
        assert_eq!(removed(&sys, "x", false, true).unwrap(), "x y");
    }

    #[test]
    fn libraries_count_as_dependencies() {
        let mut sys = system(&["app:", "libz:"]);
        for m in sys.values_mut() {
            match m.pkg.name.as_str() {
                "app" => m.pkg.sonames_needed = vec!["libz.so.1".into()],
                _ => m.pkg.sonames_provided = vec!["libz.so.1".into()],
            }
        }
        assert!(
            removed(&sys, "libz", false, false)
                .unwrap_err()
                .contains("app needs libz")
        );
    }

    #[test]
    fn virtual_names_have_alternatives() {
        let mut sys = system(&["app: sh", "bash:", "dash:"]);
        for name in ["bash", "dash"] {
            let provides = &mut sys.get_mut(name).unwrap().pkg.provides;
            provides.push("sh".parse().unwrap());
        }
        assert_eq!(removed(&sys, "bash", false, false).unwrap(), "bash");
        assert!(removed(&sys, "bash dash", false, false).is_err());
    }
}
