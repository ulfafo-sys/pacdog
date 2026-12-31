//! `-U` and `-R`: files on disk, config files, conflicts and crashes.

use std::fs;
use std::os::unix::fs::{MetadataExt, PermissionsExt, symlink};

use crate::common::System;

/// Builds a package without installing it and returns the path of the file.
fn package(sys: &System, name: &str, version: &str, toml: &str, build: &str) -> String {
    sys.recipe(name, version, toml, &format!("cd \"$PKGDIR\"\n{build}"));
    let out = sys.ok(&["-Bf", name]);
    out.lines().last().unwrap().to_owned()
}

const TOOL: &str = r#"
mkdir -p usr/bin usr/lib/tool usr/share/empty etc
echo v1 > usr/bin/tool; chmod 755 usr/bin/tool
echo data > usr/lib/tool/data; chmod 600 usr/lib/tool/data
ln usr/lib/tool/data usr/lib/tool/hard
ln -s tool usr/bin/t
echo setting=1 > etc/tool.conf
touch -d 2001-02-03T04:05:06Z usr/lib/tool/data
"#;

#[test]
fn install_then_remove_leaves_nothing() {
    let sys = System::new();
    let before = sys.snapshot();
    let pkg = package(&sys, "tool", "1", "", TOOL);
    sys.ok(&["-U", &pkg]);

    assert_eq!(sys.read("usr/bin/tool"), "v1\n");
    assert_eq!(
        fs::read_link(sys.root("usr/bin/t")).unwrap().to_str(),
        Some("tool")
    );
    let data = fs::metadata(sys.root("usr/lib/tool/data")).unwrap();
    assert_eq!(data.permissions().mode() & 0o7777, 0o600);
    assert_eq!(data.mtime(), 981173106);
    assert_eq!(
        data.ino(),
        fs::metadata(sys.root("usr/lib/tool/hard")).unwrap().ino()
    );
    assert!(sys.exists("usr/share/empty"));
    assert_eq!(sys.ok(&["-Q"]), "tool 1-1\n");
    sys.ok(&["-Qk"]);
    assert!(!sys.exists("var/lib/pacdog/journal"));

    sys.ok(&["-R", "tool"]);
    assert_eq!(sys.snapshot(), before);
    assert_eq!(sys.ok(&["-Q"]), "");
}

#[test]
fn asks_first() {
    let sys = System::new();
    let pkg = package(&sys, "tool", "1", "", TOOL);
    let run = |answer: &str| {
        let mut cmd = std::process::Command::new(env!("CARGO_BIN_EXE_pacdog"));
        cmd.arg("--root").arg(sys.root("")).args(["-U", &pkg]);
        cmd.stdin(std::process::Stdio::piped())
            .stdout(std::process::Stdio::null());
        let mut child = cmd.spawn().unwrap();
        std::io::Write::write_all(&mut child.stdin.take().unwrap(), answer.as_bytes()).unwrap();
        child.wait().unwrap().success()
    };
    assert!(!run("n\n") && !run(""));
    assert_eq!(sys.ok(&["-Q"]), "");
    assert!(
        sys.ok(&["-U", "--print", &pkg])
            .contains("install tool 1-1")
    );
    assert_eq!(sys.ok(&["-Q"]), "");
    assert!(run("\n"));
    assert_eq!(sys.ok(&["-Q"]), "tool 1-1\n");
}

#[test]
fn conflicts_change_nothing() {
    let sys = System::new();
    let a = package(&sys, "a", "1", "", "mkdir -p usr/bin; echo a > usr/bin/x");
    let b = package(
        &sys,
        "b",
        "1",
        "",
        "mkdir -p usr/bin usr/new; echo b > usr/bin/x; echo b > usr/bin/y",
    );
    // In one go, the clash is found before either is installed.
    let before = sys.snapshot();
    let err = sys.fails(&["-U", &a, &b]);
    assert!(err.contains("usr/bin/x is also in a"), "{err}");
    assert_eq!(sys.snapshot(), before);

    sys.ok(&["-U", &a]);
    let before = sys.snapshot();
    let err = sys.fails(&["-U", &b]);
    assert!(
        err.contains("b conflicts") && err.contains("usr/bin/x belongs to a"),
        "{err}"
    );
    // Another package's files can't be taken over, not even with --overwrite.
    sys.fails(&["-U", "--overwrite", "**", &b]);
    assert_eq!(sys.snapshot(), before);

    // A file nobody owns.
    sys.ok(&["-R", "a"]);
    fs::write(sys.root("usr/bin/y"), "mine").unwrap();
    assert!(
        sys.fails(&["-U", &b])
            .contains("usr/bin/y exists, and no package owns it")
    );
    sys.fails(&["-U", "--overwrite", "usr/lib/*", &b]);
    assert_eq!(sys.read("usr/bin/y"), "mine");
    sys.ok(&["-U", "--overwrite", "usr/bin/*", &b]);
    assert_eq!(sys.read("usr/bin/y"), "b\n");
}

#[test]
fn directories_and_files_dont_mix() {
    let sys = System::new();
    let pkg = package(
        &sys,
        "a",
        "1",
        "",
        "mkdir -p usr/thing; echo x > usr/thing/x",
    );
    fs::write(sys.root("usr/thing"), "a file").unwrap();
    assert!(
        sys.fails(&["-U", &pkg])
            .contains("usr/thing is a directory in a, but not on disk")
    );
    let pkg = package(&sys, "b", "1", "", "mkdir -p usr; echo x > usr/dir");
    fs::create_dir(sys.root("usr/dir")).unwrap();
    assert!(
        sys.fails(&["-U", &pkg])
            .contains("usr/dir is a directory on disk")
    );
}

#[test]
fn upgrade_drops_old_files() {
    let sys = System::new();
    let old = package(
        &sys,
        "a",
        "1",
        "",
        "mkdir -p usr/bin usr/old/deep; echo 1 > usr/bin/a; echo 1 > usr/old/deep/x",
    );
    let new = package(&sys, "a", "2", "", "mkdir -p usr/bin; echo 2 > usr/bin/a");
    sys.ok(&["-U", &old]);
    // A program that has the old file open keeps it.
    let mut open = fs::File::open(sys.root("usr/bin/a")).unwrap();
    assert!(
        sys.ok(&["-U", "--print", &new])
            .contains("upgrade a 1-1 -> 2-1")
    );
    sys.ok(&["-U", &new]);
    assert_eq!(sys.read("usr/bin/a"), "2\n");
    assert_eq!(std::io::read_to_string(&mut open).unwrap(), "1\n");
    assert!(!sys.exists("usr/old"));
    assert_eq!(sys.ok(&["-Q"]), "a 2-1\n");
    // Rolling back works the same way.
    assert!(
        sys.ok(&["-U", "--print", &old])
            .contains("downgrade a 2-1 -> 1-1")
    );
    sys.ok(&["-U", &old]);
    assert!(sys.exists("usr/old/deep/x"));
    sys.ok(&["-Qk"]);
}

/// Every combination of who changed a config file.
#[test]
fn config_files() {
    let sys = System::new();
    let conf = "backup = ['etc/a.conf']";
    let build = |v: &str| format!("mkdir -p etc; echo {v} > etc/a.conf");
    let p1 = package(&sys, "a", "1", conf, &build("one"));
    let p1b = package(&sys, "a", "1.1", conf, &build("one"));
    let p2 = package(&sys, "a", "2", conf, &build("two"));
    let p3 = package(&sys, "a", "3", "", "mkdir -p usr; touch usr/a");

    // Not edited: just replaced.
    sys.ok(&["-U", &p1]);
    sys.ok(&["-U", &p2]);
    assert_eq!(sys.read("etc/a.conf"), "two\n");
    assert!(!sys.exists("etc/a.conf.pacnew"));

    // Edited, and the package has nothing new to say.
    sys.ok(&["-U", &p1]);
    fs::write(sys.root("etc/a.conf"), "mine\n").unwrap();
    sys.ok(&["-U", &p1b]);
    assert_eq!(sys.read("etc/a.conf"), "mine\n");
    assert!(!sys.exists("etc/a.conf.pacnew"));

    // Edited, and the package has a new version.
    let out = sys.run(&["-U", &p2]);
    assert!(String::from_utf8_lossy(&out.stderr).contains("a.conf.pacnew"));
    assert_eq!(sys.read("etc/a.conf"), "mine\n");
    assert_eq!(sys.read("etc/a.conf.pacnew"), "two\n");
    sys.ok(&["-Qk"]);

    // Edited, and the package doesn't have the file anymore.
    sys.ok(&["-U", &p3]);
    assert!(!sys.exists("etc/a.conf"));
    assert_eq!(sys.read("etc/a.conf.pacsave"), "mine\n");

    // Removing keeps edits, unless told not to.
    fs::remove_file(sys.root("etc/a.conf.pacsave")).unwrap();
    for (flag, saved) in [("-R", true), ("-Rn", false)] {
        sys.ok(&["-U", &p1]);
        fs::write(sys.root("etc/a.conf"), "mine\n").unwrap();
        sys.ok(&[flag, "a"]);
        assert_eq!(sys.exists("etc/a.conf.pacsave"), saved);
        assert!(!sys.exists("etc/a.conf"));
        let _ = fs::remove_file(sys.root("etc/a.conf.pacsave"));
    }
}

/// A system that was built by hand has config files before pacdog comes along.
#[test]
fn existing_config_files_stay() {
    let sys = System::new();
    let conf = "backup = ['etc/a.conf', 'etc/b.conf', 'etc/c.conf']";
    let build = |v: &str| {
        format!("mkdir -p etc; for f in a.conf b.conf c.conf plain; do echo {v} > etc/$f; done")
    };
    let p1 = package(&sys, "a", "1", conf, &build("one"));
    let p2 = package(&sys, "a", "2", conf, &build("two"));

    fs::create_dir_all(sys.root("etc")).unwrap();
    for (name, text) in [
        ("a.conf", "mine\n"),
        ("b.conf", "one\n"),
        ("plain", "mine\n"),
    ] {
        fs::write(sys.root(&format!("etc/{name}")), text).unwrap();
    }
    std::os::unix::fs::symlink("a.conf", sys.root("etc/c.conf")).unwrap();

    // Taking over files needs permission, for config files too.
    let before = sys.snapshot();
    sys.fails(&["-U", &p1]);
    assert_eq!(sys.snapshot(), before);

    // With it, everything is replaced except the config files somebody wrote.
    let out = sys.run(&["-U", "--overwrite", "**", &p1]);
    assert!(String::from_utf8_lossy(&out.stderr).contains("a.conf.pacnew"));
    assert_eq!(sys.read("etc/plain"), "one\n");
    assert_eq!(sys.read("etc/a.conf"), "mine\n");
    assert_eq!(sys.read("etc/a.conf.pacnew"), "one\n");
    assert!(!sys.exists("etc/b.conf.pacnew"));
    let link = || fs::read_link(sys.root("etc/c.conf")).unwrap();
    assert_eq!(link().to_str(), Some("a.conf"));

    // From now on they're like any other config file.
    sys.ok(&["-U", &p2]);
    assert_eq!(sys.read("etc/a.conf"), "mine\n");
    assert_eq!(sys.read("etc/a.conf.pacnew"), "two\n");
    assert_eq!(sys.read("etc/b.conf"), "two\n");
    assert_eq!(link().to_str(), Some("a.conf"));
}

#[test]
fn shared_directories_stay() {
    let sys = System::new();
    let a = package(
        &sys,
        "a",
        "1",
        "",
        "mkdir -p usr/shared; touch usr/shared/a",
    );
    let b = package(
        &sys,
        "b",
        "1",
        "",
        "mkdir -p usr/shared; touch usr/shared/b",
    );
    let c = package(&sys, "c", "1", "", "mkdir -p usr/shared");
    sys.ok(&["-U", &a, &b, &c]);
    fs::write(sys.root("usr/shared/.hidden"), "").unwrap();
    sys.ok(&["-R", "a", "b"]);
    assert!(sys.exists("usr/shared"));
    fs::remove_file(sys.root("usr/shared/.hidden")).unwrap();
    sys.ok(&["-R", "c"]);
    assert!(!sys.exists("usr/shared"));
}

/// /lib is a symlink on LFS. Nothing may replace or delete it, or what it points to.
#[test]
fn packages_without_files() {
    let sys = System::new();
    sys.recipe(
        "tool",
        "1",
        "",
        "mkdir -p $PKGDIR/usr; echo 1 > $PKGDIR/usr/tool",
    );
    sys.recipe("all", "1", "deps = ['tool']", "");
    sys.ok(&["-S", "all"]);
    assert!(sys.exists("usr/tool"));
    assert!(sys.ok(&["-Qk", "all"]).contains("0 problems"));
    assert_eq!(sys.ok(&["-Qlq", "all"]), "");
    sys.ok(&["-R", "all"]);
    assert!(sys.exists("usr/tool"));
}

#[test]
fn read_only_directories() {
    let sys = System::new();
    let toml = "[perms]\n'etc/fixed' = { mode = '0555' }";
    for version in ["1", "2"] {
        let build = format!("mkdir -p $PKGDIR/etc/fixed; echo {version} > $PKGDIR/etc/fixed/x");
        let file = package(&sys, "fixed", version, toml, &build);
        sys.ok(&["-U", &file]);
        assert_eq!(sys.read("etc/fixed/x"), format!("{version}\n"));
    }
    // It would be 0555 with real root, who can write there anyway.
    let mode = fs::metadata(sys.root("etc/fixed")).unwrap().permissions();
    assert_eq!(mode.mode() & 0o7777, 0o755);
    sys.ok(&["-R", "fixed"]);
    assert!(!sys.exists("etc/fixed"));
}

#[test]
fn symlinked_directories_survive() {
    let sys = System::new();
    let toml = "[lint]\ntoplevel = ['lib']";
    let a = package(
        &sys,
        "a",
        "1",
        toml,
        "mkdir -p usr/lib; ln -s usr/lib lib; touch usr/lib/a",
    );
    fs::remove_file(sys.root("lib")).unwrap();
    sys.ok(&["-U", &a]);
    symlink("/usr/lib", sys.root("alias")).unwrap();
    let b = package(&sys, "b", "1", "", "mkdir -p usr/alias; touch usr/alias/b");
    symlink("lib", sys.root("usr/alias")).unwrap();
    sys.ok(&["-U", &b]);
    assert!(sys.exists("usr/lib/b"), "installed through the symlink");
    assert!(
        fs::symlink_metadata(sys.root("usr/alias"))
            .unwrap()
            .is_symlink()
    );
    sys.ok(&["-R", "b"]);
    assert!(!sys.exists("usr/lib/b"));
    assert!(
        fs::symlink_metadata(sys.root("usr/alias"))
            .unwrap()
            .is_symlink()
    );
    assert!(sys.exists("usr/lib/a"));
}

/// A package replacing its own symlink with a directory must not write through the symlink.
#[test]
fn symlink_becomes_directory() {
    let sys = System::new();
    let old = package(
        &sys,
        "a",
        "1",
        "",
        "mkdir -p usr/real; echo old > usr/real/x; ln -s real usr/doc",
    );
    let new = package(
        &sys,
        "a",
        "2",
        "",
        "mkdir -p usr/real usr/doc/sub; echo old > usr/real/x; echo new > usr/doc/x; echo new > usr/doc/sub/y",
    );
    sys.ok(&["-U", &old]);
    sys.ok(&["-U", &new]);
    assert_eq!(sys.read("usr/real/x"), "old\n");
    assert_eq!(sys.read("usr/doc/x"), "new\n");
    assert_eq!(sys.read("usr/doc/sub/y"), "new\n");
    assert!(fs::symlink_metadata(sys.root("usr/doc")).unwrap().is_dir());
    sys.ok(&["-Qk"]);
}

/// Crashes pacdog at each dangerous point of an upgrade and checks that the next run repairs it.
#[test]
fn crashes_are_recovered() {
    for (point, finished) in [("staged", false), ("mid-commit", true), ("before-db", true)] {
        let sys = System::new();
        let old = package(
            &sys,
            "a",
            "1",
            "",
            "mkdir -p usr/a; for i in 1 2 3 gone; do echo old > usr/a/$i; done",
        );
        let new = package(
            &sys,
            "a",
            "2",
            "",
            "mkdir -p usr/a usr/b; for i in 1 2 3 4; do echo new > usr/a/$i; done; ln -s 1 usr/b/l",
        );
        let other = package(&sys, "other", "1", "", "mkdir -p usr; touch usr/other");
        sys.ok(&["-U", &old]);
        let before = sys.snapshot();

        let out = sys
            .command(&["-U", &new])
            .env("PACDOG_CRASH_AT", point)
            .output()
            .unwrap();
        assert!(!out.status.success(), "{point}: it should have crashed");
        assert_ne!(
            sys.snapshot(),
            before,
            "{point}: something should be half done"
        );
        let out = sys.run(&["-Q"]);
        assert!(
            String::from_utf8_lossy(&out.stderr).contains("interrupted"),
            "{point}"
        );

        // The next command that writes anything cleans up first.
        sys.ok(&["-U", &other]);
        let version = if finished { "a 2-1\n" } else { "a 1-1\n" };
        assert!(sys.ok(&["-Q"]).starts_with(version), "{point}");
        sys.ok(&["-Qk"]);
        sys.ok(&["-R", "other"]);
        if !finished {
            assert_eq!(sys.snapshot(), before, "{point}");
        }
        let left = sys.snapshot().iter().any(|l| l.contains(".pacdog-"));
        assert!(!left, "{point}: temporary files left behind");
        assert_eq!(sys.exists("usr/a/gone"), !finished, "{point}");
    }
}

/// Only root can give files to other users, so this needs a user namespace.
#[test]
fn owners_and_setuid_as_root() {
    let sys = System::new();
    let toml =
        "[perms]\n'usr/bin/su' = { mode = '4755' }\n'usr/bin/mail' = { mode = '2755', group = 34 }";
    let pkg = package(
        &sys,
        "a",
        "1",
        toml,
        "mkdir -p usr/bin; touch usr/bin/su usr/bin/mail",
    );
    let Some(mut install) = sys.command_as_root(&["-U", &pkg]) else {
        return;
    };
    let out = install.output().unwrap();
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    let su = fs::metadata(sys.root("usr/bin/su")).unwrap();
    assert_eq!(su.permissions().mode() & 0o7777, 0o4755);
    let mail = fs::metadata(sys.root("usr/bin/mail")).unwrap();
    assert_eq!(mail.permissions().mode() & 0o7777, 0o2755);
    assert_ne!(mail.gid(), su.gid());
    // -Qk compares owners too when it's root.
    let check = sys
        .command_as_root(&["-Qk", "a"])
        .unwrap()
        .output()
        .unwrap();
    assert!(
        check.status.success(),
        "{}",
        String::from_utf8_lossy(&check.stderr)
    );
    fs::set_permissions(sys.root("usr/bin/su"), fs::Permissions::from_mode(0o755)).unwrap();
    assert!(sys.fails(&["-Qk", "a"]).contains("wrong permissions"));
}

#[test]
fn damaged_packages_are_refused() {
    let sys = System::new();
    let pkg = package(&sys, "tool", "1", "", TOOL);
    let before = sys.snapshot();
    let bytes = fs::read(&pkg).unwrap();
    // Repack with one file changed, but the same metadata.
    let dir = sys.tmp.path().join("evil");
    fs::create_dir(&dir).unwrap();
    let sh = |script: &str| {
        let ok = std::process::Command::new("sh")
            .arg("-c")
            .arg(script)
            .current_dir(&dir)
            .status();
        assert!(ok.unwrap().success());
    };
    sh(&format!(
        "tar -xf '{pkg}'; echo evil > usr/bin/tool; tar --zstd -cf '{pkg}' .PKGINFO .FILES usr etc"
    ));
    assert!(
        sys.fails(&["-U", &pkg])
            .contains("doesn't match its checksum")
    );
    assert_eq!(sys.snapshot(), before);
    fs::write(&pkg, &bytes[..bytes.len() / 2]).unwrap();
    sys.fails(&["-U", &pkg]);
    fs::write(&pkg, "not a package").unwrap();
    sys.fails(&["-U", &pkg]);
    assert_eq!(sys.snapshot(), before);
}

#[test]
fn dependencies_of_package_files() {
    let sys = System::new();
    let lib = package(
        &sys,
        "lib",
        "1",
        "provides = ['liblib']",
        "mkdir -p usr; touch usr/lib1",
    );
    let app = package(
        &sys,
        "app",
        "1",
        "deps = ['liblib']",
        "mkdir -p usr; touch usr/app",
    );
    assert!(
        sys.fails(&["-U", &app])
            .contains("app needs packages that aren't installed: liblib")
    );
    sys.ok(&["-U", "--asdeps", &lib]);
    sys.ok(&["-U", &app]);
    assert_eq!(sys.ok(&["-Qqd"]), "lib\n");
    assert!(sys.fails(&["-R", "lib"]).contains("app needs lib"));
    assert!(
        sys.ok(&["-Rs", "--print", "app"])
            .contains("remove app 1-1\nremove lib 1-1")
    );
    sys.ok(&["-Rs", "app"]);
    assert_eq!(sys.ok(&["-Q"]), "");
    let rival = package(
        &sys,
        "rival",
        "1",
        "conflicts = ['liblib']",
        "mkdir -p usr; touch usr/r",
    );
    sys.ok(&["-U", &lib]);
    assert!(
        sys.fails(&["-U", &rival])
            .contains("can't be installed together")
    );
}

#[test]
fn hooks() {
    let sys = System::new();
    fs::create_dir_all(sys.root("etc/pacdog/hooks")).unwrap();
    fs::write(
        sys.root("etc/pacdog/hooks/info.toml"),
        "description = 'Updating the info index'\npaths = ['usr/share/info/*']\n\
         command = ['/usr/bin/hook', 'arg']",
    )
    .unwrap();
    let a = package(
        &sys,
        "a",
        "1",
        "",
        "mkdir -p usr/share/info; touch usr/share/info/a",
    );
    let b = package(&sys, "b", "1", "", "mkdir -p usr/share; touch usr/share/b");
    // The hook's program isn't there yet, as on a system that's still being built.
    assert!(!sys.ok(&["-U", &a]).contains("info index"));
    // A static program that records that it ran, inside the root, and could use /proc and /dev.
    let source = r#"fn main() {
        let exe = std::fs::read_link("/proc/self/exe").unwrap();
        std::fs::write("/dev/null", "gone").unwrap();
        let arg = std::env::args().nth(1).unwrap();
        std::fs::write("/ran", format!("{} {arg}", exe.display())).unwrap();
    }"#;
    for dir in ["proc", "dev"] {
        fs::create_dir(sys.root(dir)).unwrap();
    }
    fs::write(sys.tmp.path().join("h.rs"), source).unwrap();
    let rustc = std::process::Command::new("rustc")
        .args([
            "-C",
            "target-feature=+crt-static",
            "--target",
            "x86_64-unknown-linux-gnu",
            "h.rs",
            "-o",
        ])
        .arg(sys.root("usr/bin/hook"))
        .current_dir(sys.tmp.path())
        .output()
        .unwrap();
    if !rustc.status.success() {
        eprintln!("skipped: can't build a static program here");
        return;
    }
    assert!(!sys.ok(&["-U", &b]).contains("info index"));
    assert!(sys.ok(&["-R", "a"]).contains("Updating the info index"));
    assert_eq!(sys.read("ran"), "/usr/bin/hook arg");
    // They're only there for the hook.
    for dir in ["proc", "dev"] {
        assert_eq!(fs::read_dir(sys.root(dir)).unwrap().count(), 0, "{dir}");
    }

    fs::write(sys.root("etc/pacdog/hooks/bad.toml"), "oops").unwrap();
    let out = sys.run(&["-U", &a]);
    assert!(out.status.success());
    assert!(String::from_utf8_lossy(&out.stderr).contains("skipping hooks"));
}
