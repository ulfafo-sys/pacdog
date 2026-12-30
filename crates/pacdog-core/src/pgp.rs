//! Checks upstream's PGP signatures with `gpgv`, against the keys kept in the recipe.
//!
//! `gpgv` isn't part of LFS. That's all right: signatures matter most when a recipe is bumped,
//! which happens elsewhere, and from then on the sha256 pins the file that was checked.

use std::fs;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

use base64::Engine;
use base64::engine::general_purpose::STANDARD;

use crate::error::{Error, IoContext, Result};
use crate::fsutil::{create_dirs, remove_any};

#[derive(Debug, PartialEq)]
pub enum Outcome {
    /// Signed by the key with this fingerprint.
    Good(String),
    NoGpgv,
}

/// A file and its signature, with the names upstream gave them.
pub struct Signed<'a> {
    pub file: &'a Path,
    pub filename: &'a str,
    pub sig: &'a Path,
    pub sig_filename: &'a str,
}

/// Verifies a detached signature. `scratch` is a directory for temporary files.
pub fn verify(signed: &Signed, keys: &[PathBuf], scratch: &Path) -> Result<Outcome> {
    let dir = scratch.join(format!(".gpgv-{}", std::process::id()));
    remove_any(&dir)?;
    create_dirs(&dir)?;
    let result = verify_in(signed, keys, &dir);
    remove_any(&dir)?;
    result
}

fn verify_in(signed: &Signed, keys: &[PathBuf], dir: &Path) -> Result<Outcome> {
    let keyring = dir.join("keys.gpg");
    let mut data = Vec::new();
    for key in keys {
        let text = fs::read_to_string(key).at("reading", key)?;
        data.extend(dearmor(&text).map_err(|e| Error::invalid(key, e))?);
    }
    fs::write(&keyring, data).at("writing", &keyring)?;

    let mut gpgv = Command::new("gpgv");
    gpgv.args(["--status-fd", "1", "--homedir"]).arg(dir);
    gpgv.arg("--keyring").arg(&keyring).arg(signed.sig);
    let mut unpacker = None;
    if let Some(program) = signs_uncompressed(signed.filename, signed.sig_filename) {
        // kernel.org signs the .tar inside the .tar.xz.
        let mut child = Command::new(program)
            .arg("-dc")
            .stdin(fs::File::open(signed.file).at("opening", signed.file)?)
            .stdout(Stdio::piped())
            .spawn()
            .at("starting", program)?;
        gpgv.arg("-");
        gpgv.stdin(child.stdout.take().map_or(Stdio::null(), Into::into));
        unpacker = Some(child);
    } else {
        gpgv.arg(signed.file).stdin(Stdio::null());
    }
    let out = gpgv.output();
    drop(gpgv);
    if let Some(mut child) = unpacker {
        let _ = child.wait();
    }
    let out = match out {
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(Outcome::NoGpgv),
        out => out.at("starting", "gpgv")?,
    };

    let status = String::from_utf8_lossy(&out.stdout);
    if out.status.success()
        && let Some(fingerprint) = signer(&status)
    {
        return Ok(Outcome::Good(fingerprint));
    }
    let why = String::from_utf8_lossy(&out.stderr);
    Err(Error::other(format!(
        "{} has no valid signature from the keys in the recipe:\n  {}",
        signed.filename,
        why.trim().replace('\n', "\n  ")
    )))
}

/// Reads the fingerprint of the key that made a good signature from gpgv's status output. gpgv's
/// exit code isn't enough, because it's also happy with keys that were revoked or had expired.
fn signer(status: &str) -> Option<String> {
    let line = |tag: &str| {
        let mut lines = status.lines().filter_map(|l| l.strip_prefix("[GNUPG:] "));
        lines.find_map(|l| l.strip_prefix(tag)?.strip_prefix(' '))
    };
    // Fingerprint, date, time of the signature, and more.
    let mut valid = line("VALIDSIG")?.split(' ');
    let fingerprint = valid.next()?;
    let signed: u64 = valid.nth(1)?.parse().ok()?;
    if line("REVKEYSIG").is_some() {
        return None;
    }
    if line("EXPKEYSIG").is_some() {
        // Old releases stay valid when their key expires. New ones shouldn't be using it.
        let expired: u64 = line("KEYEXPIRED")?.parse().ok()?;
        if signed >= expired {
            return None;
        }
    }
    Some(fingerprint.to_owned())
}

/// The program that unpacks `file`, if `sig` is for the uncompressed version: `linux.tar.sign`
/// belongs to `linux.tar`, not to `linux.tar.xz`.
fn signs_uncompressed(file: &str, sig: &str) -> Option<&'static str> {
    let signed = [".sign", ".sig", ".asc"]
        .iter()
        .find_map(|e| sig.strip_suffix(e))?;
    let (inner, extension) = file.rsplit_once('.')?;
    let program = match extension {
        "xz" => "xz",
        "gz" => "gzip",
        "bz2" => "bzip2",
        "zst" => "zstd",
        _ => return None,
    };
    (signed == inner).then_some(program)
}

/// Unpacks ASCII-armored keys, since `gpgv` only reads binary ones.
fn dearmor(text: &str) -> Result<Vec<u8>, String> {
    let mut out = Vec::new();
    let mut lines = text.lines().map(str::trim);
    while let Some(line) = lines.next() {
        if line != "-----BEGIN PGP PUBLIC KEY BLOCK-----" {
            continue;
        }
        // Headers, then an empty line, then the data, then a checksum starting with '='.
        let body: String = lines
            .by_ref()
            .take_while(|l| !l.starts_with("-----END"))
            .skip_while(|l| !l.is_empty())
            .take_while(|l| !l.starts_with('='))
            .collect();
        out.extend(
            STANDARD
                .decode(body)
                .map_err(|e| format!("damaged key: {e}"))?,
        );
    }
    if out.is_empty() {
        return Err("no PGP public key in this file".into());
    }
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn which_file_is_signed() {
        assert_eq!(signs_uncompressed("a.tar.xz", "a.tar.sign"), Some("xz"));
        assert_eq!(signs_uncompressed("a.tar.gz", "a.tar.asc"), Some("gzip"));
        assert_eq!(signs_uncompressed("a.tar.xz", "a.tar.xz.sig"), None);
        assert_eq!(signs_uncompressed("a.tar.gz", "a.tar.gz.asc"), None);
    }

    #[test]
    fn expired_and_revoked_keys() {
        // What gpgv says about openssl-4.0.1, signed three months before the key expired.
        let status = "[GNUPG:] NEWSIG\n[GNUPG:] KEYEXPIRED 1788873729\n\
             [GNUPG:] EXPKEYSIG 216094DFD0CB81EF OpenSSL <openssl@openssl.org>\n\
             [GNUPG:] VALIDSIG BA5473A2B0587B07FB27CF2D216094DFD0CB81EF 2026-06-09 1781005219 0 4\n";
        assert!(signer(status).unwrap().starts_with("BA5473A2"));
        assert_eq!(signer(&status.replace("1781005219", "1790000000")), None);
        assert_eq!(signer(&status.replace("EXPKEYSIG", "REVKEYSIG")), None);
        assert!(signer(&status.replace("EXPKEYSIG", "GOODSIG")).is_some());
        assert_eq!(
            signer("[GNUPG:] ERRSIG 216094DFD0CB81EF 1 10 00 1781005219 9"),
            None
        );
    }

    #[test]
    fn armor() {
        let key = "junk\n-----BEGIN PGP PUBLIC KEY BLOCK-----\nVersion: 1\n\naGVs\nbG8=\n=abcd\n-----END PGP PUBLIC KEY BLOCK-----\n";
        assert_eq!(dearmor(key).unwrap(), b"hello");
        assert_eq!(dearmor(&key.repeat(2)).unwrap(), b"hellohello");
        assert!(dearmor("nothing").is_err());
    }

    /// Makes a key, signs with it, and checks good, tampered and foreign signatures.
    #[test]
    fn signatures() {
        let tmp = tempfile::tempdir().unwrap();
        let dir = tmp.path();
        let sh = |script: &str| {
            let mut cmd = Command::new("bash");
            cmd.args(["-euc", script])
                .current_dir(dir)
                .env("GNUPGHOME", dir);
            cmd.output().unwrap()
        };
        let made = sh(r#"
            chmod 700 .
            for who in upstream mallory; do
                gpg --batch -q --passphrase '' --quick-gen-key $who@localhost ed25519 sign never
                gpg --batch -q --armor --export $who@localhost > $who.asc
            done
            echo contents > x.tar; xz -k x.tar
            gpg --batch -q -u upstream@localhost --detach-sign -o x.tar.xz.sig x.tar.xz
            gpg --batch -q -u upstream@localhost --armor --detach-sign -o x.tar.sign x.tar
            gpg --batch -q -u mallory@localhost --detach-sign -o evil.sig x.tar.xz
            gpgconf --kill all
        "#);
        if !made.status.success() {
            eprintln!("skipped: {}", String::from_utf8_lossy(&made.stderr));
            return;
        }
        let check = |sig: &str| {
            let signed = Signed {
                file: &dir.join("x.tar.xz"),
                filename: "x.tar.xz",
                sig: &dir.join(sig),
                sig_filename: sig,
            };
            verify(&signed, &[dir.join("upstream.asc")], dir)
        };
        assert!(matches!(check("x.tar.xz.sig").unwrap(), Outcome::Good(f) if f.len() == 40));
        assert!(matches!(check("x.tar.sign").unwrap(), Outcome::Good(_)));
        assert!(
            check("evil.sig")
                .unwrap_err()
                .to_string()
                .contains("no valid signature")
        );
        sh("echo tampered | xz > x.tar.xz");
        assert!(check("x.tar.xz.sig").is_err());
        assert!(check("x.tar.sign").is_err());
    }
}
