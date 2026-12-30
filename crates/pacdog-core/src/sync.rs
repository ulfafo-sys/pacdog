//! `-Sy`: gets the latest recipes, with git or as a snapshot.

use std::fs;
use std::io::Read;
use std::path::Path;
use std::process::{Command, Stdio};

use crate::config::RepoConfig;
use crate::error::{Error, IoContext, Result};
use crate::event::{Event, Events};
use crate::fetch::download;
use crate::fsutil::{create_dirs, remove_any, write_synced};
use crate::repo::Repo;
use crate::root::Root;

/// Updates the recipe repo in the root. `force` throws the old copy away first.
pub fn sync(root: &Root, config: &RepoConfig, force: bool, events: &mut Events) -> Result<()> {
    if let Some(dir) = &config.dir {
        // That's somebody's working copy, not ours to reset.
        let dir = dir.display();
        events(Event::Note(format!(
            "using the recipes in {dir} as they are"
        )));
        return Ok(());
    }
    let url = config.url.as_deref().ok_or_else(|| {
        let file = root.config();
        Error::other(format!(
            "no recipe repo is configured. Add one to {}:\n  [repo]\n  url = \"https://...\"",
            file.display()
        ))
    })?;
    let dir = root.repo();
    let revision = |dir: &Path| {
        let repo = Repo {
            dir: dir.to_owned(),
            ..Repo::default()
        };
        repo.revision()
            .map(|r| r.chars().take(10).collect::<String>())
    };
    let before = revision(&dir);
    let is_snapshot = [".tar.gz", ".tgz"].iter().any(|e| url.ends_with(e));
    if is_snapshot {
        snapshot(root, url, events)?;
    } else {
        git(&dir, url, config.branch.as_deref().unwrap_or("main"), force)?;
    }
    let after = revision(&dir).unwrap_or_else(|| "unknown".into());
    events(Event::Note(match before {
        Some(before) if before == after => format!("recipes are up to date ({after})"),
        Some(before) => format!("recipes updated: {before} -> {after}"),
        None => format!("got the recipes ({after})"),
    }));
    Ok(())
}

fn git(dir: &Path, url: &str, branch: &str, force: bool) -> Result<()> {
    if force || !dir.join(".git").exists() {
        remove_any(dir)?;
        if let Some(parent) = dir.parent() {
            create_dirs(parent)?;
        }
        let mut clone = Command::new("git");
        clone
            .args(["clone", "--quiet", "--branch", branch, "--", url])
            .arg(dir);
        return run(clone);
    }
    // Not `git pull`: this copy never has changes of its own that would need merging.
    for args in [
        &["remote", "set-url", "--", "origin", url][..],
        &["fetch", "--quiet", "--", "origin", branch],
        &["reset", "--quiet", "--hard", "FETCH_HEAD"],
        &["clean", "--quiet", "-fdx"],
    ] {
        let mut git = Command::new("git");
        git.arg("-C").arg(dir).args(args);
        run(git)?;
    }
    Ok(())
}

fn run(mut command: Command) -> Result<()> {
    command.env("GIT_TERMINAL_PROMPT", "0").stdin(Stdio::null());
    let out = command.output().map_err(|e| {
        Error::other(format!(
            "couldn't run git: {e}\nWithout git, repo.url can also point to a .tar.gz snapshot"
        ))
    })?;
    if out.status.success() {
        return Ok(());
    }
    let stderr = String::from_utf8_lossy(&out.stderr);
    Err(Error::other(format!("git failed: {}", stderr.trim())))
}

/// Downloads a tarball of the repo, the kind forges offer for every branch, and swaps it in.
fn snapshot(root: &Root, url: &str, events: &mut Events) -> Result<()> {
    let dir = root.repo();
    let tarball = dir.with_added_extension("tar.gz");
    let new = dir.with_added_extension("new");
    let hash = download(url, "recipes", &tarball, events)?;
    remove_any(&new)?;
    create_dirs(&new)?;
    let mut tar = Command::new("tar");
    tar.args(["--no-same-owner", "--strip-components=1", "-xzf"]);
    tar.arg(&tarball).arg("-C").arg(&new);
    let out = tar.output().at("running tar on", &tarball)?;
    if !out.status.success() {
        let why = String::from_utf8_lossy(&out.stderr);
        return Err(Error::invalid(&tarball, why.trim()));
    }
    let revision = archive_commit(&tarball).unwrap_or_else(|| hash.to_string());
    write_synced(&new.join(".pacdog-rev"), revision.as_bytes())?;

    let old = dir.with_added_extension("old");
    remove_any(&old)?;
    if dir.exists() {
        fs::rename(&dir, &old).at("renaming", &dir)?;
    }
    fs::rename(&new, &dir).at("renaming", &new)?;
    remove_any(&old)?;
    remove_any(&tarball)
}

/// `git archive`, which is what forges use, notes the commit in a comment at the very start.
fn archive_commit(tarball: &Path) -> Option<String> {
    let mut gzip = Command::new("gzip")
        .arg("-dc")
        .arg(tarball)
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .ok()?;
    let mut start = Vec::new();
    let read = gzip.stdout.take()?.take(2048).read_to_end(&mut start);
    let _ = gzip.kill();
    let _ = gzip.wait();
    read.ok()?;
    let text = String::from_utf8_lossy(&start);
    let commit = text.split("comment=").nth(1)?.get(..40)?;
    let is_hex = commit.bytes().all(|b| b.is_ascii_hexdigit());
    is_hex.then(|| commit.to_owned())
}
