//! A throwaway system for one test: a root, a recipe repo and a config in a temp directory.
//! Nothing here ever touches the real `/`.

#![allow(dead_code)] // not every test file uses every helper

use std::fs;
use std::io::{Read, Write};
use std::net::TcpListener;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::process::{Command, Output};

pub struct System {
    pub tmp: tempfile::TempDir,
}

impl System {
    pub fn new() -> Self {
        let sys = System {
            tmp: tempfile::tempdir().unwrap(),
        };
        for dir in ["root/etc", "root/usr/lib", "root/usr/bin", "repo"] {
            fs::create_dir_all(sys.tmp.path().join(dir)).unwrap();
        }
        std::os::unix::fs::symlink("usr/lib", sys.root("lib")).unwrap();
        // Something that was there first, so removing packages can't take these directories along.
        for dir in ["etc", "usr/lib", "usr/bin"] {
            fs::write(sys.root(dir).join(".keep"), "").unwrap();
        }
        sys
    }

    /// A path inside the root.
    pub fn root(&self, path: &str) -> PathBuf {
        self.tmp.path().join("root").join(path)
    }

    pub fn repo(&self, path: &str) -> PathBuf {
        self.tmp.path().join("repo").join(path)
    }

    pub fn config(&self, text: &str) {
        fs::write(self.root("etc/pacdog.toml"), text).unwrap();
    }

    /// Writes a recipe. `toml` goes after name, version and summary.
    pub fn recipe(&self, name: &str, version: &str, toml: &str, build: &str) {
        let dir = self.repo(name);
        fs::create_dir_all(&dir).unwrap();
        let head =
            format!("name = '{name}'\nversion = '{version}'\nsummary = 'The {name} package'\n");
        fs::write(dir.join("pkg.toml"), head + toml).unwrap();
        fs::write(dir.join("build"), build).unwrap();
        fs::set_permissions(dir.join("build"), fs::Permissions::from_mode(0o755)).unwrap();
    }

    pub fn command(&self, args: &[&str]) -> Command {
        let mut cmd = Command::new(env!("CARGO_BIN_EXE_pacdog"));
        cmd.arg("--root").arg(self.root(""));
        cmd.arg("--repo").arg(self.repo(""));
        cmd.arg("--noconfirm").args(args);
        cmd.current_dir(self.tmp.path());
        cmd
    }

    /// The same command as root of a user namespace, where pacdog behaves as it does for the real
    /// root. Returns `None` on systems that don't allow it.
    pub fn command_as_root(&self, args: &[&str]) -> Option<Command> {
        let unshare = ["--user", "--map-auto", "--map-root-user"];
        let works = Command::new("unshare").args(unshare).arg("true").output();
        if !works.is_ok_and(|o| o.status.success()) {
            eprintln!("skipped: can't become root in a user namespace here");
            return None;
        }
        let plain = self.command(args);
        let mut cmd = Command::new("unshare");
        cmd.args(unshare)
            .arg("--")
            .arg(plain.get_program())
            .args(plain.get_args());
        cmd.current_dir(self.tmp.path());
        Some(cmd)
    }

    pub fn run(&self, args: &[&str]) -> Output {
        self.command(args).output().unwrap()
    }

    /// Runs a command that should work, and returns what it printed.
    #[track_caller]
    pub fn ok(&self, args: &[&str]) -> String {
        let out = self.run(args);
        let (stdout, stderr) = text(&out);
        assert!(
            out.status.success(),
            "{args:?} failed\n--- stdout\n{stdout}\n--- stderr\n{stderr}"
        );
        stdout
    }

    /// Runs a command that should fail with exit code 1, and returns its errors.
    #[track_caller]
    pub fn fails(&self, args: &[&str]) -> String {
        let out = self.run(args);
        let (stdout, stderr) = text(&out);
        assert_eq!(
            out.status.code(),
            Some(1),
            "{args:?} should fail\n--- stdout\n{stdout}\n--- stderr\n{stderr}"
        );
        stderr
    }

    pub fn read(&self, path: &str) -> String {
        fs::read_to_string(self.root(path)).unwrap_or_else(|e| panic!("{path}: {e}"))
    }

    pub fn exists(&self, path: &str) -> bool {
        self.root(path).symlink_metadata().is_ok()
    }

    /// Everything in the root except pacdog's own files: path, type, mode and contents.
    pub fn snapshot(&self) -> Vec<String> {
        let mut out = Vec::new();
        walk(&self.root(""), &self.root(""), &mut out);
        out.sort();
        out
    }
}

fn walk(base: &Path, dir: &Path, out: &mut Vec<String>) {
    for entry in fs::read_dir(dir).unwrap() {
        let path = entry.unwrap().path();
        let rel = path.strip_prefix(base).unwrap();
        if ["var/lib/pacdog", "var/cache/pacdog", "var/tmp/pacdog"].contains(&rel.to_str().unwrap())
        {
            continue;
        }
        let meta = path.symlink_metadata().unwrap();
        // Directories pacdog's own files live in don't count either.
        let ours = ["var", "var/lib", "var/cache", "var/tmp"].contains(&rel.to_str().unwrap());
        let data = if meta.is_symlink() {
            format!("-> {}", fs::read_link(&path).unwrap().display())
        } else if meta.is_file() {
            format!("{:?}", fs::read(&path).unwrap())
        } else {
            "dir".into()
        };
        if !ours {
            out.push(format!(
                "{} {:o} {data}",
                rel.display(),
                meta.permissions().mode()
            ));
        }
        if meta.is_dir() {
            walk(base, &path, out);
        }
    }
}

fn text(out: &Output) -> (String, String) {
    (
        String::from_utf8_lossy(&out.stdout).into_owned(),
        String::from_utf8_lossy(&out.stderr).into_owned(),
    )
}

pub fn sha256(data: &[u8]) -> String {
    let mut data = data;
    pacdog_core::check::hash_reader(&mut data)
        .unwrap()
        .to_string()
}

/// Serves `body` once per connection, on a random port.
pub fn serve(body: Vec<u8>, connections: usize) -> String {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let url = format!("http://{}", listener.local_addr().unwrap());
    std::thread::spawn(move || {
        for stream in listener.incoming().take(connections) {
            let mut stream = stream.unwrap();
            let _ = stream.read(&mut [0; 4096]);
            let head = format!("HTTP/1.1 200 OK\r\nContent-Length: {}\r\n\r\n", body.len());
            let _ = stream.write_all(head.as_bytes());
            let _ = stream.write_all(&body);
        }
    });
    url
}
