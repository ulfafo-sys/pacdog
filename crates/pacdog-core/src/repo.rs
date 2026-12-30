//! The recipe repo: a directory with one subdirectory per recipe.

use std::collections::BTreeMap;
use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;

use crate::check::hash_file;
use crate::error::{Error, IoContext, Result};
use crate::recipe::{Origin, Recipe};
use crate::types::PkgName;

#[derive(Clone, Debug, Default)]
pub struct Repo {
    pub dir: PathBuf,
    pub recipes: BTreeMap<PkgName, Recipe>,
    /// Recipes that don't parse. They only matter once something needs them.
    pub broken: BTreeMap<String, String>,
}

impl Repo {
    /// Loads every recipe in `dir`. A repo that hasn't been synced yet is empty.
    pub fn load(dir: &Path) -> Result<Repo> {
        let mut repo = Repo {
            dir: dir.to_owned(),
            ..Repo::default()
        };
        if !dir.exists() {
            return Ok(repo);
        }
        for entry in fs::read_dir(dir).at("reading", dir)? {
            let path = entry.at("reading", dir)?.path();
            if !path.join("pkg.toml").is_file() {
                continue;
            }
            match Recipe::load(&path) {
                Ok(recipe) => {
                    repo.recipes.insert(recipe.name.clone(), recipe);
                }
                Err(e) => {
                    let name = path.file_name().unwrap_or_default();
                    repo.broken
                        .insert(name.to_string_lossy().into_owned(), e.to_string());
                }
            }
        }
        Ok(repo)
    }

    pub fn get(&self, name: &PkgName) -> Result<&Recipe> {
        if let Some(recipe) = self.recipes.get(name) {
            return Ok(recipe);
        }
        match self.broken.get(name.as_str()) {
            Some(why) => Err(Error::other(why.clone())),
            None => Err(Error::NoRecipe(name.clone())),
        }
    }

    /// Recipes that list `name` in `provides`.
    pub fn providers(&self, name: &PkgName) -> impl Iterator<Item = &Recipe> {
        self.recipes
            .values()
            .filter(move |r| r.provides.contains(name))
    }

    /// The commit the repo is at. Reads `.git` directly, because git refuses to look at a
    /// repo owned by someone else and may not be installed.
    pub fn revision(&self) -> Option<String> {
        if let Ok(rev) = fs::read_to_string(self.dir.join(".pacdog-rev")) {
            return Some(rev.trim().to_owned());
        }
        let git = self.dir.join(".git");
        let head = fs::read_to_string(git.join("HEAD")).ok()?;
        let Some(name) = head.trim().strip_prefix("ref: ") else {
            return Some(head.trim().to_owned());
        };
        if let Ok(rev) = fs::read_to_string(git.join(name)) {
            return Some(rev.trim().to_owned());
        }
        let packed = fs::read_to_string(git.join("packed-refs")).ok()?;
        packed
            .lines()
            .find_map(|l| l.strip_suffix(name)?.strip_suffix(' '))
            .map(str::to_owned)
    }
}

impl Repo {
    /// Looks for mistakes that parsing a single recipe can't catch.
    pub fn lint(&self) -> Vec<String> {
        let mut problems: Vec<String> = self.broken.values().cloned().collect();
        let known =
            |n: &PkgName| self.recipes.contains_key(n) || self.providers(n).next().is_some();
        for recipe in self.recipes.values() {
            let from_options = recipe
                .options
                .values()
                .flat_map(|o| o.deps.iter().chain(&o.makedeps));
            let deps = recipe
                .deps
                .iter()
                .chain(&recipe.makedeps)
                .chain(&recipe.checkdeps);
            for dep in deps.chain(from_options).filter(|d| !known(d)) {
                problems.push(format!(
                    "{}: no recipe for its dependency '{dep}'",
                    recipe.name
                ));
            }
            for source in &recipe.sources {
                let Origin::File(file) = &source.origin else {
                    continue;
                };
                match hash_file(&recipe.dir.join(file)) {
                    Ok(hash) if hash == source.sha256 => {}
                    Ok(hash) => problems.push(format!(
                        "{}: {file} has changed; its sha256 is now {hash}",
                        recipe.name
                    )),
                    Err(e) => problems.push(format!("{}: {e}", recipe.name)),
                }
            }
            for script in ["build", "check"] {
                let path = recipe.dir.join(script);
                // -n only parses, it doesn't run anything.
                let result = Command::new("bash").arg("-n").arg(&path).output();
                if path.exists()
                    && let Ok(out) = result
                    && !out.status.success()
                {
                    let why = String::from_utf8_lossy(&out.stderr);
                    problems.push(format!("{}: {}", recipe.name, why.trim()));
                }
            }
        }
        problems
    }
}
