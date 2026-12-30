//! `-Sc`: trims old packages and sources from the cache.

use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::io;
use std::path::{Path, PathBuf};

use crate::archive::Package;
use crate::db::Installed;
use crate::error::{IoContext, Result};
use crate::fetch::{cached_path, cached_sig_path};
use crate::recipe::Origin;
use crate::repo::Repo;
use crate::root::Root;
use crate::types::PkgName;

/// Files that can go, with their sizes. Every package keeps its `keep` newest versions and the
/// one that's installed, because those are what you roll back to. Sources stay if a recipe still
/// uses them.
pub fn unneeded(
    root: &Root,
    repo: &Repo,
    installed: &Installed,
    keep: usize,
) -> Result<Vec<(PathBuf, u64)>> {
    let mut doomed = Vec::new();
    let mut packages: BTreeMap<PkgName, Vec<Package>> = BTreeMap::new();
    for path in files(&root.packages())? {
        match Package::open(&path) {
            Ok(p) => packages.entry(p.info.name.clone()).or_default().push(p),
            // Half-written or damaged.
            Err(_) => doomed.push(path),
        }
    }
    for (name, mut versions) in packages {
        versions.sort_by(|a, b| b.info.evr().compare(&a.info.evr()));
        let current = installed.get(&name).map(|m| m.pkg.evr());
        let old = versions.into_iter().skip(keep);
        doomed.extend(
            old.filter(|p| Some(p.info.evr()) != current)
                .map(|p| p.path),
        );
    }

    // Without recipes there's no telling which sources are in use.
    if !repo.recipes.is_empty() {
        let used: BTreeSet<PathBuf> = repo
            .recipes
            .values()
            .flat_map(|r| &r.sources)
            .filter(|s| matches!(s.origin, Origin::Url(_)))
            .flat_map(|s| [Some(cached_path(root, s)), cached_sig_path(root, s)])
            .flatten()
            .collect();
        let sources = files(&root.sources())?;
        doomed.extend(sources.into_iter().filter(|p| !used.contains(p)));
    }

    doomed
        .into_iter()
        .map(|path| {
            let size = fs::symlink_metadata(&path).at("reading", &path)?.len();
            Ok((path, size))
        })
        .collect()
}

fn files(dir: &Path) -> Result<Vec<PathBuf>> {
    let entries = match fs::read_dir(dir) {
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(Vec::new()),
        entries => entries.at("reading", dir)?,
    };
    let mut paths = Vec::new();
    for entry in entries {
        paths.push(entry.at("reading", dir)?.path());
    }
    paths.sort();
    Ok(paths)
}
