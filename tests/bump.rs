//! `pacdog-bump`, with a made-up nvchecker and a local web server.

use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::process::{Command, Output};

#[path = "common/serve.rs"]
mod serve;

struct Setup {
    tmp: tempfile::TempDir,
}

const RECIPE: &str = r#"# About this recipe
name    = "foo"
version = "1.0"   # the version
release = 3
summary = "x"

[[source]]
url    = "@url@/foo-{version}.txt"  # main source
sha256 = "0000000000000000000000000000000000000000000000000000000000000000"

[update]
source = "github"
repo   = "foo/foo"
ignore = ["rc"]
"#;

/// An installed package, as in pacdog's own database.
const META: &str = r#"reason = "explicit"
installed = 2027-01-01T00:00:00Z
name = "@name@"
version = "1.0"
release = 1
epoch = 0
summary = ""
url = ""
license = []
size = 0
built = 2027-01-01T00:00:00Z
deps = []
provides = []
conflicts = []
backup = []
sonames_provided = []
sonames_needed = []

[options]
"#;

impl Setup {
    fn new(url: &str) -> Self {
        let s = Setup {
            tmp: tempfile::tempdir().unwrap(),
        };
        fs::create_dir_all(s.path("repo/foo")).unwrap();
        fs::create_dir_all(s.path("bin")).unwrap();
        fs::write(s.path("repo/foo/pkg.toml"), RECIPE.replace("@url@", url)).unwrap();
        fs::write(
            s.path("repo/foo/build"),
            "mkdir -p $PKGDIR/usr; cp foo-* $PKGDIR/usr/foo",
        )
        .unwrap();
        s.git(&["init", "-qb", "main"]);
        s.git(&["config", "user.name", "test"]);
        s.git(&["config", "user.email", "test@localhost"]);
        s.git(&["add", "-A"]);
        s.git(&["commit", "-qm", "start"]);
        s
    }

    fn path(&self, p: &str) -> PathBuf {
        self.tmp.path().join(p)
    }

    fn git(&self, args: &[&str]) -> String {
        let out = Command::new("git")
            .arg("-C")
            .arg(self.path("repo"))
            .args(args)
            .output()
            .unwrap();
        assert!(
            out.status.success(),
            "{}",
            String::from_utf8_lossy(&out.stderr)
        );
        String::from_utf8(out.stdout).unwrap()
    }

    /// Installs a fake nvchecker that always finds these versions.
    fn upstream(&self, json: &str) {
        let script = format!(
            "#!/bin/sh\n[ \"$1 $2 $3 $4 $5\" = '--logger pretty -l warning -c' ] || exit 2\n\
             for last; do :; done\ngrep -q '^oldver = ' \"$last\" || exit 0\ncp \"$last\" '{}'\n\
             out=$(sed -n 's/^newver = \"\\(.*\\)\"/\\1/p' \"$last\")\necho '{json}' > \"$out\"\n",
            self.path("config-seen").display()
        );
        fs::write(self.path("bin/nvchecker"), script).unwrap();
        fs::set_permissions(
            self.path("bin/nvchecker"),
            fs::Permissions::from_mode(0o755),
        )
        .unwrap();
    }

    fn run(&self, args: &[&str]) -> Output {
        let path = std::env::var("PATH").unwrap();
        Command::new(env!("CARGO_BIN_EXE_pacdog-bump"))
            .arg("--repo")
            .arg(self.path("repo"))
            .arg("--cache")
            .arg(self.path("cache"))
            .args(args)
            .env("PATH", format!("{}:{path}", self.path("bin").display()))
            .output()
            .unwrap()
    }

    fn recipe(&self) -> String {
        fs::read_to_string(self.path("repo/foo/pkg.toml")).unwrap()
    }
}

fn text(out: &Output) -> String {
    let both = [&out.stdout[..], &out.stderr[..]].concat();
    String::from_utf8_lossy(&both).into_owned()
}

fn sha256(file: &Path) -> String {
    pacdog_core::check::hash_file(file).unwrap().to_string()
}

#[test]
fn bumps_and_commits() {
    let url = serve::serve(b"new version\n".to_vec(), 1);
    let s = Setup::new(&url);
    s.upstream(r#"{"version": 2, "data": {"foo": {"version": "1.1"}}}"#);
    let before = s.recipe();

    let out = s.run(&["--all", "--print"]);
    assert!(text(&out).contains("foo: 1.0 -> 1.1"), "{}", text(&out));
    assert_eq!(s.recipe(), before);

    let out = s.run(&["--all", "--build"]);
    assert!(out.status.success(), "{}", text(&out));
    fs::write(s.path("expected"), "new version\n").unwrap();
    // Only the values changed. Comments and layout are as they were.
    let want = before
        .replace("version = \"1.0\"", "version = \"1.1\"")
        .replace("release = 3", "release = 1")
        .replace(&"0".repeat(64), &sha256(&s.path("expected")));
    assert_eq!(s.recipe(), want);
    assert_eq!(s.git(&["log", "-1", "--format=%s"]), "foo: 1.0 → 1.1\n");
    assert_eq!(s.git(&["status", "--porcelain"]), "");
    let config = fs::read_to_string(s.path("config-seen")).unwrap();
    assert!(
        config.contains("git = \"https://github.com/foo/foo.git\""),
        "{config}"
    );

    assert!(text(&s.run(&["--all"])).contains("everything is up to date"));
}

#[test]
fn looks_at_what_is_installed() {
    let s = Setup::new("http://unused");
    for name in ["bar", "local"] {
        fs::create_dir(s.path(&format!("repo/{name}"))).unwrap();
        fs::write(s.path(&format!("repo/{name}/build")), "").unwrap();
    }
    let bar = s.recipe().replace("foo", "bar");
    fs::write(s.path("repo/bar/pkg.toml"), &bar).unwrap();
    let local = "name = 'local'\nversion = '1'\nsummary = 'no [update] section'\n";
    fs::write(s.path("repo/local/pkg.toml"), local).unwrap();
    s.upstream(r#"{"foo": "1.1", "bar": "1.1"}"#);
    let root = s.path("root");
    fs::create_dir(&root).unwrap();
    let run =
        |args: &[&str]| s.run(&[&["--root", root.to_str().unwrap(), "--print"], args].concat());

    let out = run(&[]);
    assert!(!out.status.success());
    assert!(text(&out).contains("use --all"), "{}", text(&out));

    // The last one has no recipe any more.
    for name in ["foo", "local", "gone"] {
        let dir = root.join("var/lib/pacdog/local").join(name);
        fs::create_dir_all(&dir).unwrap();
        fs::write(dir.join("meta.toml"), META.replace("@name@", name)).unwrap();
    }
    let out = run(&[]);
    assert!(out.status.success(), "{}", text(&out));
    assert_eq!(text(&out), "foo: 1.0 -> 1.1\n");
    let asked = || fs::read_to_string(s.path("config-seen")).unwrap();
    assert!(asked().contains("[foo]") && !asked().contains("[bar]"));

    // By name it doesn't matter what's installed.
    assert_eq!(text(&run(&["bar"])), "bar: 1.0 -> 1.1\n");
    // By now it knows about both, until told to ask again.
    fs::remove_file(s.path("config-seen")).unwrap();
    let both = "bar: 1.0 -> 1.1\nfoo: 1.0 -> 1.1\n";
    let all = text(&run(&["--all"]));
    assert!(all.starts_with(both), "{all}");
    assert!(all.contains("2 of 2 versions are from the last 24 hours"));
    assert!(!s.path("config-seen").exists());
    assert_eq!(text(&run(&["--all", "--refresh"])), both);
    assert!(asked().contains("[foo]") && asked().contains("[bar]"));
    // A different question needs a new answer.
    fs::write(
        s.path("repo/bar/pkg.toml"),
        bar.replace("bar/bar", "bar/new"),
    )
    .unwrap();
    run(&["--all"]);
    assert!(!asked().contains("[foo]") && asked().contains("[bar]"));
}

#[test]
fn leaves_things_alone_when_it_should() {
    let url = serve::serve(b"new\n".to_vec(), 1);
    let s = Setup::new(&url);
    let before = s.recipe();
    s.upstream(r#"{"foo": "1.1rc1"}"#);
    assert!(text(&s.run(&["--all"])).contains("everything is up to date"));
    s.upstream(r#"{"foo": "0.9"}"#);
    assert!(text(&s.run(&["--all", "--refresh"])).contains("everything is up to date"));
    s.upstream("{}");
    assert!(text(&s.run(&["--all", "--refresh"])).contains("found no version of foo"));

    // A new version that doesn't build is reported, not committed.
    fs::write(s.path("repo/foo/build"), "echo broken upstream; false").unwrap();
    s.git(&["commit", "-qam", "break it"]);
    let out = s.run(&["--build", "foo=1.1"]);
    assert!(!out.status.success());
    assert!(text(&out).contains("broken upstream"), "{}", text(&out));
    assert_eq!(s.recipe(), before);

    // Somebody is working on this one.
    fs::write(s.path("repo/foo/pkg.toml"), before.clone() + "# wip\n").unwrap();
    let out = s.run(&["foo=1.1"]);
    assert!(text(&out).contains("aren't committed"), "{}", text(&out));
}

#[test]
fn a_dead_link_changes_nothing() {
    let s = Setup::new("http://127.0.0.1:1");
    let before = s.recipe();
    let out = s.run(&["foo=1.1"]);
    assert!(!out.status.success());
    assert_eq!(s.recipe(), before);
}

/// Upstream signs its releases, and the recipe has the key.
#[test]
fn signatures_are_required() {
    let s = Setup::new("http://unused");
    let sh = |script: &str| {
        let mut cmd = Command::new("bash");
        cmd.args(["-euc", script])
            .current_dir(s.tmp.path())
            .env("GNUPGHOME", s.path("gpg"));
        cmd.output().unwrap()
    };
    let made = sh(r#"
        mkdir -m700 gpg; mkdir repo/foo/keys
        for who in upstream mallory; do
            gpg --batch -q --passphrase '' --quick-gen-key $who@localhost ed25519 sign never
        done
        gpg --batch -q --armor --export upstream@localhost > repo/foo/keys/upstream.asc
        echo genuine > release
        for who in upstream mallory; do
            gpg --batch -q -u $who@localhost --armor --detach-sign -o $who.sig release
        done
        gpgconf --kill all
    "#);
    if !made.status.success() {
        eprintln!("skipped: {}", text(&made));
        return;
    }
    for (signer, good) in [("mallory", false), ("upstream", true)] {
        let url = serve::serve(fs::read(s.path("release")).unwrap(), 1);
        let sig = serve::serve(fs::read(s.path(&format!("{signer}.sig"))).unwrap(), 1);
        let recipe = RECIPE.replace("@url@", &url).replace(
            "\n[update]",
            &format!("sig = \"{sig}/foo-{{version}}.txt.asc\"\n\n[update]"),
        );
        fs::write(s.path("repo/foo/pkg.toml"), &recipe).unwrap();
        s.git(&["add", "-A"]);
        s.git(&["commit", "-qm", signer]);
        let out = s.run(&["foo=1.1"]);
        assert_eq!(out.status.success(), good, "{}", text(&out));
        if good {
            assert!(text(&out).contains("good signature"), "{}", text(&out));
        } else {
            assert!(text(&out).contains("no valid signature"), "{}", text(&out));
            assert_eq!(s.recipe(), recipe);
        }
    }
}

#[test]
fn brings_the_new_cargo_lock() {
    let tmp = tempfile::tempdir().unwrap();
    let lock = "version = 4\n\n[[package]]\nname = \"foo\"\nversion = \"1.1.0\"\n";
    fs::create_dir(tmp.path().join("foo-1.1")).unwrap();
    let tarball = |with_lock: bool| {
        fs::write(tmp.path().join("foo-1.1/main.rs"), "").unwrap();
        if with_lock {
            fs::write(tmp.path().join("foo-1.1/Cargo.lock"), lock).unwrap();
        }
        let out = Command::new("tar")
            .arg("-czC")
            .args([tmp.path(), "foo-1.1".as_ref()])
            .output()
            .unwrap();
        assert!(out.status.success());
        out.stdout
    };
    for with_lock in [false, true] {
        let url = serve::serve(tarball(with_lock), 1);
        let s = Setup::new(&url);
        let recipe = s
            .recipe()
            .replace("foo-{version}.txt", "foo-{version}.tar.gz")
            .replace(
                "summary = \"x\"",
                "summary = \"x\"\ncrates  = \"Cargo.lock\"",
            );
        fs::write(s.path("repo/foo/pkg.toml"), &recipe).unwrap();
        fs::write(s.path("repo/foo/Cargo.lock"), "version = 4\n").unwrap();
        s.git(&["add", "-A"]);
        s.git(&["commit", "-qm", "crates"]);

        let out = s.run(&["foo=1.1"]);
        assert_eq!(out.status.success(), with_lock, "{}", text(&out));
        let found = fs::read_to_string(s.path("repo/foo/Cargo.lock")).unwrap();
        if with_lock {
            assert_eq!(found, lock);
        } else {
            assert!(text(&out).contains("no Cargo.lock"), "{}", text(&out));
            assert_eq!((s.recipe(), &*found), (recipe, "version = 4\n"));
        }
        assert_eq!(s.git(&["status", "--porcelain"]), "");
    }
}

#[test]
fn updates_the_list_of_go_modules() {
    let tmp = tempfile::tempdir().unwrap();
    fs::create_dir(tmp.path().join("foo-1.1")).unwrap();
    let sum = "a.org/B v1.0.0 h1:x=\na.org/B v1.0.0/go.mod h1:y=\n";
    fs::write(tmp.path().join("foo-1.1/go.sum"), sum).unwrap();
    let out = Command::new("tar")
        .arg("-czC")
        .args([tmp.path(), "foo-1.1".as_ref()])
        .output()
        .unwrap();
    assert!(out.status.success());
    let s = Setup::new(&serve::serve(out.stdout, 1));
    let recipe = s
        .recipe()
        .replace("foo-{version}.txt", "foo-{version}.tar.gz")
        .replace(
            "summary = \"x\"",
            "summary = \"x\"\nmodules = \"go.modules\"",
        );
    fs::write(s.path("repo/foo/pkg.toml"), &recipe).unwrap();
    // Nothing to download: both are listed and in the cache. The third is no longer used.
    let cache = s.path("cache/sources");
    fs::create_dir_all(&cache).unwrap();
    let [zip, module] = ["zip", "mod"].map(|kind| {
        let file = s.path(kind);
        fs::write(&file, kind).unwrap();
        let hash = sha256(&file);
        let name = format!("{hash}-a.org+!b@v1.0.0.{kind}");
        fs::rename(file, cache.join(name)).unwrap();
        hash
    });
    let new = format!("{zip}  a.org/!b/@v/v1.0.0.zip\n{module}  a.org/!b/@v/v1.0.0.mod\n");
    let old = format!("{zip}  a.org/c/@v/v1.0.0.zip\n{new}");
    fs::write(s.path("repo/foo/go.modules"), &old).unwrap();
    s.git(&["add", "-A"]);
    s.git(&["commit", "-qm", "modules"]);

    let out = s.run(&["foo=1.1"]);
    assert!(out.status.success(), "{}", text(&out));
    let found = fs::read_to_string(s.path("repo/foo/go.modules")).unwrap();
    assert_eq!(found, new);
    assert_eq!(s.git(&["status", "--porcelain"]), "");
}
