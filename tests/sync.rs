//! `-S`, `-Su`, `-Sy` and `-Sc`.

use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::process::Command;

use crate::common::{IGNORE_HOST, System, serve};

fn file(name: &str) -> String {
    format!("mkdir -p $PKGDIR/usr/share; echo $VERSION > $PKGDIR/usr/share/{name}")
}

fn simple(sys: &System, name: &str, version: &str, toml: &str) {
    sys.recipe(name, version, toml, &file(name));
}

#[test]
fn marking_decides_what_gets_removed() {
    let sys = System::new();
    simple(&sys, "lib", "1", "");
    simple(&sys, "app", "1", "deps = ['lib']");
    sys.ok(&["-S", "app"]);
    let info = sys.ok(&["-Qi", "lib"]);
    assert_eq!(sys.ok(&["-Qeq"]), "app\n");

    // Neither of these changes anything.
    let err = sys.fails(&["-D", "--asexplicit", "lib", "nope"]);
    assert!(err.contains("nope"), "{err}");
    let plan = sys.ok(&["-D", "--asexplicit", "--print", "lib"]);
    assert_eq!(plan, "lib: dependency -> explicit\n");
    assert_eq!(sys.ok(&["-Qi", "lib"]), info);

    assert_eq!(sys.ok(&["-D", "--asexplicit", "lib"]), plan);
    assert!(sys.ok(&["-D", "--asexplicit", "lib"]).contains("already"));
    assert_eq!(sys.ok(&["-Qeq"]), "app\nlib\n");
    assert!(sys.ok(&["-Qk", "lib"]).contains("0 problems"));
    sys.ok(&["-Rs", "app"]);
    assert_eq!(sys.ok(&["-Qq"]), "lib\n");

    // And back, with everything else about the package as it was.
    sys.ok(&["-S", "app"]);
    sys.ok(&["-D", "--asdeps", "lib"]);
    assert_eq!(sys.ok(&["-Qi", "lib"]), info);
    sys.ok(&["-Rs", "app"]);
    assert_eq!(sys.ok(&["-Q"]), "");
}

#[test]
fn installing_tells_about_newer_versions() {
    let sys = System::new();
    let bin = sys.tmp.path().join("bin");
    let asked = sys.tmp.path().join("asked");
    fs::create_dir(&bin).unwrap();
    let nvchecker = |script: &str| {
        let script = format!("#!/bin/sh\nfor last; do :; done\n{script}\n");
        fs::write(bin.join("nvchecker"), script).unwrap();
        let mode = fs::Permissions::from_mode(0o755);
        fs::set_permissions(bin.join("nvchecker"), mode).unwrap();
    };
    let path = format!("{}:{}", bin.display(), std::env::var("PATH").unwrap());
    let run = |args: &[&str]| {
        let out = sys.command(args).env("PATH", &path).output().unwrap();
        let err = String::from_utf8_lossy(&out.stderr).into_owned();
        assert!(out.status.success(), "{err}");
        err
    };
    nvchecker(&format!(
        "cp \"$last\" '{}'; out=$(sed -n 's/^newver = \"\\(.*\\)\"/\\1/p' \"$last\")\n\
         echo '{{\"app\": \"2\", \"lib\": \"1\"}}' > \"$out\"",
        asked.display()
    ));
    let update = "[update]\nsource = 'github'\nrepo = 'a/b'";
    simple(&sys, "lib", "1", update);
    simple(&sys, "quiet", "1", "");
    simple(&sys, "lost", "1", update);
    let app = format!("deps = ['lib', 'quiet', 'lost']\n{update}");
    simple(&sys, "app", "1", &app);

    // It's what the recipe says that gets installed.
    let err = run(&["-S", "app"]);
    assert!(
        err.contains("app 2 is out, but the recipe is for 1"),
        "{err}"
    );
    assert!(err.contains("newest version of: lost"), "{err}");
    assert!(!err.contains("lib") && !err.contains("quiet"), "{err}");
    assert!(sys.ok(&["-Q"]).contains("app 1-1\n"));

    // Upgrades don't ask about everything again, and a preview doesn't ask at all.
    fs::remove_file(&asked).unwrap();
    simple(&sys, "lib", "2", update);
    run(&["-Su"]);
    run(&["-S", "--print", "app"]);
    assert!(!asked.exists());
    // The answers are good for a day.
    let err = run(&["-S", "app"]);
    assert!(err.contains("app 2 is out"), "{err}");
    assert!(!asked.exists());
    let cache = sys.root("var/cache/pacdog/versions.json");
    fs::write(&cache, "damaged").unwrap();
    run(&["-S", "app"]);
    let config = fs::read_to_string(&asked).unwrap();
    assert!(config.contains("[app]") && !config.contains("[lib]"));

    // No answer is no reason to stop.
    nvchecker("echo noise >&2; exit 3");
    fs::remove_file(&cache).unwrap();
    let err = run(&["-S", "app"]);
    assert!(err.contains("couldn't look for newer versions"), "{err}");
    assert!(!err.contains("noise"), "{err}");
}

#[test]
fn deep_chain_from_an_empty_root() {
    let sys = System::new();
    simple(&sys, "e", "1", "");
    simple(&sys, "d", "1", "deps = ['e']");
    simple(&sys, "c", "1", "deps = ['d']");
    simple(&sys, "b", "1", "deps = ['c', 'e']");
    simple(&sys, "a", "1", "deps = ['b', 'c']");
    let plan = sys.ok(&["-S", "--print", "a"]);
    let order: Vec<&str> = plan
        .lines()
        .filter_map(|l| l.strip_prefix("install "))
        .collect();
    assert_eq!(order, ["e 1-1", "d 1-1", "c 1-1", "b 1-1", "a 1-1"]);
    assert_eq!(sys.ok(&["-Q"]), "");

    sys.ok(&["-S", "a"]);
    assert_eq!(sys.ok(&["-Qqe"]), "a\n");
    assert_eq!(sys.ok(&["-Qqd"]), "b\nc\nd\ne\n");
    assert!(sys.ok(&["-S", "--needed", "a"]).contains("nothing to do"));
    assert!(sys.ok(&["-Su"]).contains("nothing to do"));
    // Reinstalling uses the cache, unless told otherwise.
    assert!(!sys.ok(&["-S", "a"]).contains("Building"));
    assert!(sys.ok(&["-Sf", "a"]).contains("Building a"));
    sys.ok(&["-Rs", "a"]);
    assert_eq!(sys.ok(&["-Q"]), "");
}

#[test]
fn a_failure_keeps_what_was_finished() {
    let sys = System::new();
    simple(&sys, "good", "1", "");
    sys.recipe("bad", "1", "deps = ['good']", "echo nope; false");
    simple(&sys, "top", "1", "deps = ['bad']");
    assert!(sys.fails(&["-S", "top"]).contains("building bad failed"));
    assert_eq!(sys.ok(&["-Q"]), "good 1-1\n");
    assert!(!sys.exists("var/lib/pacdog/journal"));
    simple(&sys, "bad", "1", "deps = ['good']");
    let out = sys.ok(&["-S", "top"]);
    assert!(!out.contains("Building good"), "{out}");
    assert_eq!(sys.ok(&["-Qqe"]), "top\n");
}

fn git(dir: &std::path::Path, args: &[&str]) {
    let mut cmd = Command::new("git");
    cmd.arg("-C").arg(dir);
    cmd.args(["-c", "user.name=test", "-c", "user.email=test@localhost"]);
    let out = cmd.args(args).output().unwrap();
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
}

/// Runs pacdog with its own copy of the recipes instead of using the test's directly.
fn synced(sys: &System, args: &[&str]) -> std::process::Output {
    let mut cmd = Command::new(env!("CARGO_BIN_EXE_pacdog"));
    cmd.arg("--root")
        .arg(sys.root(""))
        .arg("--noconfirm")
        .args(args)
        .env(IGNORE_HOST, "1");
    cmd.output().unwrap()
}

fn synced_ok(sys: &System, args: &[&str]) -> String {
    let out = synced(sys, args);
    let text = String::from_utf8_lossy(&out.stdout).into_owned();
    assert!(
        out.status.success(),
        "{text}{}",
        String::from_utf8_lossy(&out.stderr)
    );
    text
}

#[test]
fn syu_with_git() {
    let sys = System::new();
    let err = synced(&sys, &["-Sy"]);
    assert!(String::from_utf8_lossy(&err.stderr).contains("no recipe repo is configured"));

    simple(&sys, "lib", "1", "");
    simple(&sys, "app", "1", "deps = ['lib']");
    git(&sys.repo(""), &["init", "-qb", "main"]);
    git(&sys.repo(""), &["add", "-A"]);
    git(&sys.repo(""), &["commit", "-qm", "one"]);
    sys.config(&format!("[repo]\nurl = '{}'", sys.repo("").display()));
    assert!(synced_ok(&sys, &["-Sy", "app"]).contains("got the recipes"));
    assert_eq!(synced_ok(&sys, &["-Q"]), "app 1-1\nlib 1-1\n");

    simple(&sys, "lib", "1.1", "");
    git(&sys.repo(""), &["commit", "-qam", "lib: 1 -> 1.1"]);
    // Changes in pacdog's own copy don't get in the way.
    fs::write(sys.root("var/lib/pacdog/repos/main/lib/pkg.toml"), "junk").unwrap();
    let out = synced_ok(&sys, &["-Syu"]);
    assert!(out.contains("recipes updated:"), "{out}");
    assert!(out.contains("upgrade lib 1-1 -> 1.1-1"), "{out}");
    assert_eq!(synced_ok(&sys, &["-Q"]), "app 1-1\nlib 1.1-1\n");
    assert_eq!(sys.read("usr/share/lib"), "1.1\n");
    // The reason and the commit are recorded.
    assert_eq!(synced_ok(&sys, &["-Qqd"]), "lib\n");
    assert!(!synced_ok(&sys, &["-Qi", "lib"]).contains("unknown"));

    let out = synced_ok(&sys, &["-Syyu"]);
    assert!(out.contains("nothing to do"), "{out}");

    // Rolling back from the cache.
    let old = sys.root("var/cache/pacdog/packages/lib-1-1.pkg.tar.zst");
    synced_ok(&sys, &["-U", old.to_str().unwrap()]);
    assert_eq!(sys.read("usr/share/lib"), "1\n");
}

#[test]
fn sync_from_a_snapshot() {
    let sys = System::new();
    simple(&sys, "app", "1", "");
    git(&sys.repo(""), &["init", "-qb", "main"]);
    git(&sys.repo(""), &["add", "-A"]);
    git(&sys.repo(""), &["commit", "-qm", "one"]);
    let archive = sys.tmp.path().join("main.tar.gz");
    let to = archive.to_str().unwrap();
    git(
        &sys.repo(""),
        &["archive", "--prefix=recipes-main/", "-o", to, "main"],
    );
    let rev = Command::new("git")
        .arg("-C")
        .arg(sys.repo(""))
        .args(["rev-parse", "HEAD"])
        .output();
    let rev = String::from_utf8(rev.unwrap().stdout).unwrap();

    let url = serve(fs::read(&archive).unwrap(), 2);
    sys.config(&format!("[repo]\nurl = '{url}/main.tar.gz'"));
    let out = synced_ok(&sys, &["-Sy", "app"]);
    assert!(
        out.contains(&format!("got the recipes ({})", &rev[..10])),
        "{out}"
    );
    assert!(synced_ok(&sys, &["-Sy"]).contains("up to date"));
    assert_eq!(synced_ok(&sys, &["-Q"]), "app 1-1\n");
}

#[test]
fn a_working_copy_is_never_reset() {
    let sys = System::new();
    simple(&sys, "app", "1", "");
    assert!(sys.ok(&["-Syy"]).contains("as they are"));
    assert!(sys.repo("app/pkg.toml").exists());
}

#[test]
fn holds_and_options() {
    let sys = System::new();
    simple(&sys, "glibc", "1", "");
    simple(&sys, "app", "1", "[options.x]");
    sys.ok(&["-S", "glibc", "app"]);
    simple(&sys, "glibc", "2", "");
    let out = sys.run(&["-Su"]);
    assert!(String::from_utf8_lossy(&out.stderr).contains("glibc is held at 1-1"));
    assert_eq!(sys.ok(&["-Q", "glibc"]), "glibc 1-1\n");
    sys.ok(&["-S", "glibc"]);
    assert_eq!(sys.ok(&["-Q", "glibc"]), "glibc 2-1\n");

    sys.config("[options]\nx = true");
    assert!(sys.ok(&["-Su"]).contains("reinstall app 1-1  (build)"));
    assert!(sys.ok(&["-Su"]).contains("nothing to do"));
}

/// A library whose soname is in the file `soname` of its recipe, and a program linked to it. The
/// program's build makes its own copy to link with, since builds here use the host's libraries.
fn library(sys: &System, version: &str, soname: &str) {
    let build = r#"
        soname=$(cat "$RECIPEDIR/soname")
        mkdir -p $PKGDIR/usr/lib
        echo 'int foo(void) { return 1; }' | gcc -shared -xc -o $PKGDIR/usr/lib/$soname.0 -Wl,-soname,$soname -
        ln -s $soname.0 $PKGDIR/usr/lib/$soname
    "#;
    sys.recipe("libfoo", version, "", build);
    fs::write(sys.repo("libfoo/soname"), soname).unwrap();
}

fn program(sys: &System, name: &str, soname: &str, before_linking: &str) {
    let build = r#"
        echo 'int foo(void) { return 1; }' | gcc -shared -xc -o libfoo.so -Wl,-soname,$(cat "$RECIPEDIR/soname") -
        mkdir -p $PKGDIR/usr/bin
        echo 'int foo(void); int main(void) { return !foo(); }' | gcc -xc -o $PKGDIR/usr/bin/$NAME - -L. -lfoo
    "#;
    sys.recipe(
        name,
        "1",
        "deps = ['libfoo']",
        &format!("{before_linking}\n{build}"),
    );
    fs::write(sys.repo(name).join("soname"), soname).unwrap();
}

#[test]
fn soname_change_rebuilds_users() {
    let sys = System::new();
    library(&sys, "1", "libfoo.so.1");
    program(&sys, "app", "libfoo.so.1", "");
    program(&sys, "tool", "libfoo.so.1", "");
    simple(&sys, "bystander", "1", "deps = ['libfoo']");
    sys.ok(&["-S", "app", "tool", "bystander"]);

    // Same soname: nothing to rebuild.
    library(&sys, "1.1", "libfoo.so.1");
    assert!(!sys.ok(&["-Su"]).contains("Building app"));

    // During the first rebuild the old library still has to be there.
    library(&sys, "2", "libfoo.so.2");
    let old = sys.root("usr/lib/libfoo.so.1");
    program(&sys, "app", "libfoo.so.2", "");
    program(&sys, "tool", "libfoo.so.2", "false");
    let out = sys.run(&["-Su"]);
    let stdout = String::from_utf8_lossy(&out.stdout).into_owned();
    assert!(
        stdout.contains("keeping usr/lib/libfoo.so.1 until"),
        "{stdout}"
    );
    assert!(
        stdout.contains("app has to be rebuilt: libfoo.so.1 was replaced"),
        "{stdout}"
    );
    assert!(stdout.contains("Building app"), "{stdout}");
    assert!(!stdout.contains("Building bystander"), "{stdout}");
    // `tool` failed to build, so it still runs with the old library, symlink target and all.
    assert!(!out.status.success());
    assert!(old.exists() && sys.exists("usr/lib/libfoo.so.2"));

    // The next -Su remembers what's left to do, and cleans up.
    program(&sys, "tool", "libfoo.so.2", "");
    let out = sys.ok(&["-Su"]);
    assert!(
        out.contains("Building tool") && !out.contains("Building app"),
        "{out}"
    );
    assert!(
        out.contains("deleting usr/lib/libfoo.so.1, nothing uses it"),
        "{out}"
    );
    assert!(!old.exists() && !sys.exists("usr/lib/libfoo.so.1.0"));
    assert!(sys.ok(&["-Su"]).contains("nothing to do"));
    sys.ok(&["-Qk"]);

    // Rolling the library back over a kept one isn't a conflict.
    let old = sys.root("var/cache/pacdog/packages/libfoo-1.1-1.pkg.tar.zst");
    let out = sys.run(&["-U", old.to_str().unwrap()]);
    assert!(out.status.success());
    assert!(String::from_utf8_lossy(&out.stderr).contains("run -Syu"));
    let new = sys.root("var/cache/pacdog/packages/libfoo-2-1.pkg.tar.zst");
    assert!(sys.exists("usr/lib/libfoo.so.2"));
    sys.ok(&["-U", new.to_str().unwrap()]);
    assert!(!sys.exists("usr/lib/libfoo.so.1"));
    sys.ok(&["-Qk"]);
}

#[test]
fn undeclared_links_are_reported() {
    let sys = System::new();
    library(&sys, "1", "libfoo.so.1");
    program(&sys, "app", "libfoo.so.1", "");
    sys.ok(&["-S", "libfoo"]);
    let toml = fs::read_to_string(sys.repo("app/pkg.toml")).unwrap();
    fs::write(
        sys.repo("app/pkg.toml"),
        toml.replace("deps = ['libfoo']", ""),
    )
    .unwrap();
    let out = sys.run(&["-S", "app"]);
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(
        stderr.contains("app links against libfoo.so.1 from libfoo, which isn't in its deps"),
        "{stderr}"
    );
}

#[test]
fn fetch_only_and_cleaning() {
    let sys = System::new();
    let body = b"data".to_vec();
    let url = serve(body.clone(), 1);
    let source = format!(
        "[[source]]\nurl = '{url}/data.txt'\nsha256 = '{}'",
        crate::common::sha256(&body)
    );
    simple(&sys, "app", "1", &source);
    assert!(sys.ok(&["-Sw", "app"]).contains("fetch app"));
    assert_eq!(sys.ok(&["-Q"]), "");
    sys.ok(&["-S", "app"]); // the server only answers once

    for v in ["2", "3", "4", "5"] {
        simple(&sys, "app", v, "");
        sys.ok(&["-B", "app"]);
    }
    let count = |dir: &str| fs::read_dir(sys.root(dir)).unwrap().count();
    assert_eq!(
        (
            count("var/cache/pacdog/packages"),
            count("var/cache/pacdog/sources")
        ),
        (5, 1)
    );
    sys.ok(&["-Sc"]);
    // The three newest, and version 1 because it's installed. No recipe uses the source anymore.
    assert_eq!(
        (
            count("var/cache/pacdog/packages"),
            count("var/cache/pacdog/sources")
        ),
        (4, 0)
    );
    assert!(sys.exists("var/cache/pacdog/packages/app-1-1.pkg.tar.zst"));
    assert!(!sys.exists("var/cache/pacdog/packages/app-2-1.pkg.tar.zst"));
    assert!(sys.ok(&["-Sc"]).contains("nothing to clean"));
}

#[test]
fn build_root_has_to_have_the_dependencies() {
    let sys = System::new();
    simple(&sys, "app", "1", "makedeps = ['cmake']");
    simple(&sys, "cmake", "1", "");
    // The host isn't managed by pacdog, so there's no way to tell.
    sys.ok(&["-S", "--print", "app"]);
    let buildroot = System::new();
    simple(&buildroot, "other", "1", "");
    buildroot.ok(&["-S", "other"]);
    let path = buildroot.root("");
    let path = path.to_str().unwrap();
    let err = sys.fails(&["-S", "--buildroot", path, "app"]);
    assert!(
        err.contains("app needs packages that aren't installed in the build root"),
        "{err}"
    );
    assert!(err.contains("cmake"), "{err}");
}
