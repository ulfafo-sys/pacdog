//! Downloads sources and checks them. Everything is fetched before anything is built, which is
//! what lets builds run without a network.

use std::fs::{self, File};
use std::io::{self, Read, Write};
use std::path::{Path, PathBuf};
use std::sync::LazyLock;
use std::thread::sleep;
use std::time::Duration;

use sha2::{Digest, Sha256 as Hasher};

use crate::check::hash_file;
use crate::error::{Error, IoContext, Result};
use crate::event::{Event, Events};
use crate::fsutil::{create_dirs, remove_any};
use crate::pgp::{self, Outcome, Signed};
use crate::recipe::{Origin, Recipe, Source, url_filename};
use crate::root::Root;
use crate::types::Sha256;

const ATTEMPTS: u32 = 3;

/// Shared, so that hundreds of crates come over one connection.
static AGENT: LazyLock<ureq::Agent> = LazyLock::new(|| {
    ureq::Agent::config_builder()
        .timeout_connect(Some(Duration::from_secs(30)))
        .timeout_recv_response(Some(Duration::from_secs(60)))
        // Without this, some servers compress what they send, and checksums and signatures don't
        // match. download.samba.org does that.
        .accept_encoding("identity")
        .user_agent(concat!("pacdog/", env!("CARGO_PKG_VERSION")))
        .build()
        .into()
});

/// Makes sure every source of `recipe` is present and correct. Returns their paths, in order.
pub fn fetch(root: &Root, recipe: &Recipe, events: &mut Events) -> Result<Vec<PathBuf>> {
    recipe
        .sources
        .iter()
        .map(|source| fetch_source(root, recipe, source, events))
        .collect()
}

fn fetch_source(
    root: &Root,
    recipe: &Recipe,
    source: &Source,
    events: &mut Events,
) -> Result<PathBuf> {
    let url = match &source.origin {
        Origin::File(file) => {
            // Local files are checked as well, so an edited patch can't slip through.
            let path = recipe.dir.join(file);
            let found = hash_file(&path)?;
            check_hash(&path.display().to_string(), source.sha256, found)?;
            return Ok(path);
        }
        Origin::Url(url) => url,
    };

    // The hash in the name means recipes can't collide, and a stale file is never picked up.
    let path = cached_path(root, source);
    if path.exists() {
        if hash_file(&path)? == source.sha256 {
            check_signature(root, recipe, source, &path, events)?;
            return Ok(path);
        }
        events(Event::Warning(format!(
            "{} is damaged, downloading it again",
            path.display()
        )));
        remove_any(&path)?;
    }

    let part = path.with_added_extension("part");
    let found = download(url, &source.filename, &part, events)?;
    if let Err(e) = check_hash(url, source.sha256, found) {
        remove_any(&part)?;
        return Err(e);
    }
    fs::rename(&part, &path).at("renaming", &part)?;
    check_signature(root, recipe, source, &path, events)?;
    Ok(path)
}

/// Checks upstream's signature, if the recipe says there is one.
fn check_signature(
    root: &Root,
    recipe: &Recipe,
    source: &Source,
    file: &Path,
    events: &mut Events,
) -> Result<()> {
    let (Some(url), Some(sig)) = (&source.sig, cached_sig_path(root, source)) else {
        return Ok(());
    };
    let sig_filename = url_filename(url);
    if !sig.exists() {
        let part = sig.with_added_extension("part");
        download(url, sig_filename, &part, events)?;
        fs::rename(&part, &sig).at("renaming", &part)?;
    }
    let signed = Signed {
        file,
        filename: &source.filename,
        sig: &sig,
        sig_filename,
    };
    match pgp::verify(&signed, &recipe.keys()?, &root.sources()) {
        Ok(Outcome::Good(_)) => {
            events(Event::Note(format!(
                "{} has a good signature",
                source.filename
            )));
            Ok(())
        }
        Ok(Outcome::NoGpgv) => {
            events(Event::Note(format!(
                "gpgv isn't installed, so {} was only checked by its sha256",
                source.filename
            )));
            Ok(())
        }
        Err(e) => {
            // It may just be a damaged download. Don't hold on to it.
            remove_any(&sig)?;
            Err(e)
        }
    }
}

/// Where the signature is kept. Named after the hash of the file it's for.
pub fn cached_sig_path(root: &Root, source: &Source) -> Option<PathBuf> {
    let name = url_filename(source.sig.as_deref()?);
    Some(root.sources().join(format!("{}-{name}", source.sha256)))
}

pub fn cached_path(root: &Root, source: &Source) -> PathBuf {
    let name = format!("{}-{}", source.sha256, source.filename);
    root.sources().join(name)
}

fn check_hash(what: &str, expected: Sha256, found: Sha256) -> Result<()> {
    if expected == found {
        return Ok(());
    }
    Err(Error::other(format!(
        "{what} doesn't match its checksum\n  expected {expected}\n  found    {found}"
    )))
}

/// Downloads `url` to `to`, hashing it on the way.
pub fn download(url: &str, label: &str, to: &Path, events: &mut Events) -> Result<Sha256> {
    if let Some(parent) = to.parent() {
        create_dirs(parent)?;
    }
    let mut attempt = 1;
    loop {
        match try_download(url, label, to, events) {
            Ok(hash) => return Ok(hash),
            // A 404 won't get better by asking again, and neither will a full disk.
            Err(Failure::Network(why)) if attempt < ATTEMPTS => {
                events(Event::Warning(format!("{url}: {why}, trying again")));
                sleep(Duration::from_secs(attempt.into()));
                attempt += 1;
            }
            Err(Failure::Network(why) | Failure::Refused(why)) => {
                remove_any(to)?;
                return Err(Error::other(format!("downloading {url}: {why}")));
            }
            Err(Failure::Local(e)) => return Err(e),
        }
    }
}

enum Failure {
    Network(String),
    Refused(String),
    Local(Error),
}

fn try_download(url: &str, label: &str, to: &Path, events: &mut Events) -> Result<Sha256, Failure> {
    let response = AGENT.get(url).call().map_err(|e| match e {
        ureq::Error::StatusCode(code) if code < 500 && code != 429 => {
            Failure::Refused(format!("the server answered {code}"))
        }
        e => Failure::Network(e.to_string()),
    })?;

    let total = response.body().content_length();
    let mut body = response.into_body().into_reader();
    let mut file = File::create(to)
        .at("creating", to)
        .map_err(Failure::Local)?;
    let mut hasher = Hasher::new();
    let mut buffer = vec![0; 64 * 1024];
    let mut done = 0;
    loop {
        events(Event::Download {
            file: label,
            done,
            total,
        });
        let n = match body.read(&mut buffer) {
            Ok(0) => break,
            Ok(n) => n,
            Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
            Err(e) => return Err(Failure::Network(e.to_string())),
        };
        hasher.update(&buffer[..n]);
        file.write_all(&buffer[..n])
            .at("writing", to)
            .map_err(Failure::Local)?;
        done += n as u64;
    }
    if total.is_some_and(|t| t != done) {
        return Err(Failure::Network("the connection was cut off".into()));
    }
    file.sync_all().at("syncing", to).map_err(Failure::Local)?;
    events(Event::Downloaded { file: label });
    Ok(Sha256(hasher.finalize().into()))
}
