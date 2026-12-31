//! `-B`: the sandbox, the checks after a build, and the package that comes out.

use std::fs;

use crate::common::{System, serve, sha256};

const HELLO: &str = r#"
mkdir -p "$PKGDIR/usr/bin"
printf '#!/bin/sh\necho hi\n' > "$PKGDIR/usr/bin/hello"
chmod 755 "$PKGDIR/usr/bin/hello"
"#;

#[test]
fn hello() {
    let sys = System::new();
    sys.recipe("hello", "1.0", "", HELLO);
    let out = sys.ok(&["-B", "hello"]);
    let path = sys.root("var/cache/pacdog/packages/hello-1.0-1.pkg.tar.zst");
    assert!(out.contains(path.to_str().unwrap()), "{out}");
    let path = path.to_str().unwrap();
    assert!(sys.ok(&["-Qip", path]).contains("Version       : 1.0-1"));
    assert!(sys.ok(&["-Qlqp", path]).ends_with("usr/bin/hello\n"));
    assert!(sys.ok(&["-B", "hello"]).contains("already built"));
    assert!(sys.ok(&["-Bf", "hello"]).contains("Building hello"));

    // Plain tar can read it, with the metadata first and root as the owner.
    let tar = std::process::Command::new("tar")
        .args(["-tvf", path])
        .output()
        .unwrap();
    let list = String::from_utf8(tar.stdout).unwrap();
    let lines: Vec<&str> = list.lines().collect();
    assert!(
        lines[0].ends_with(".PKGINFO") && lines[1].ends_with(".FILES"),
        "{list}"
    );
    assert!(lines[4].contains("-rwxr-xr-x 0/0"), "{list}");
}

/// Tries to get out of the sandbox, and fails the build with a message if anything works.
fn escape_attempts(sys: &System) -> String {
    let secret = sys.tmp.path().join("secret");
    fs::write(&secret, "x").unwrap();
    // Not `! command`: bash's -e ignores failures of inverted commands.
    let script = r#"
        leak() { echo "LEAK: $1"; exit 1; }
        [ "$(id -u)" != 0 ] || leak "running as root"
        [ ! -e "@secret@" ] || leak "files outside are visible"
        for dir in /home /root /mnt; do [ ! -e $dir ] || leak "$dir is visible"; done
        for dir in / /usr /etc /run /dev "$RECIPEDIR"; do
            if touch "$dir/pacdog-was-here" 2>/dev/null; then leak "$dir is writable"; fi
        done
        [ "$(ls /proc | grep -c '^[0-9]')" -lt 10 ] || leak "other processes are visible"
        [ "$(tail -n +3 /proc/net/dev | wc -l)" = 1 ] || leak "there are network interfaces"
        if (exec 3<>/dev/tcp/1.1.1.1/80) 2>/dev/null; then leak "the network works"; fi
        [ "$(grep NoNewPrivs /proc/self/status | tr -dc 0-9)" = 1 ] || leak "setuid works"
        [ "$(grep CapEff /proc/self/status | cut -f2)" = 0000000000000000 ] || leak "capabilities"
        [ "$(id -G | wc -w)" = 1 ] || [ "$(id -u)" = "$OUTER" ] || leak "extra groups"
        [ -z "${SECRET_FROM_OUTSIDE:-}" ] || leak "the environment is passed on"

        # What builds do need works.
        for f in /tmp/x /dev/null /dev/shm/x /var/tmp/y; do echo x > $f; done
        head -c1 /dev/urandom > /dev/null
        [ "$PWD" = /build/src ]
        mkdir -p "$PKGDIR/usr"; echo "$VERSION $NAME" > "$PKGDIR/usr/out"
    "#;
    let outer = unsafe { libc::getuid() }.to_string();
    script
        .replace("@secret@", secret.to_str().unwrap())
        .replace("$OUTER", &outer)
}

#[test]
fn sandbox_holds() {
    let sys = System::new();
    sys.recipe("probe", "1", "", &escape_attempts(&sys));
    let mut cmd = sys.command(&["-B", "probe"]);
    let out = cmd.env("SECRET_FROM_OUTSIDE", "1").output().unwrap();
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
}

/// The same as root, where builds have to switch to another user instead.
#[test]
fn sandbox_holds_as_root() {
    let sys = System::new();
    sys.recipe("probe", "1", "", &escape_attempts(&sys));
    sys.config("[build]\nuser = 'nobody'");
    let Some(mut cmd) = sys.command_as_root(&["-B", "probe"]) else {
        return;
    };
    let out = cmd.env("SECRET_FROM_OUTSIDE", "1").output().unwrap();
    let (stdout, stderr) = (
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr),
    );
    assert!(out.status.success(), "{stdout}{stderr}");

    sys.config("[build]\nuser = 'root'");
    let out = sys
        .command_as_root(&["-Bf", "probe"])
        .unwrap()
        .output()
        .unwrap();
    assert!(String::from_utf8_lossy(&out.stderr).contains("can't be root"));
    sys.config("[build]\nuser = 'no-such-user'");
    let out = sys
        .command_as_root(&["-Bf", "probe"])
        .unwrap()
        .output()
        .unwrap();
    assert!(String::from_utf8_lossy(&out.stderr).contains("useradd --system"));
}

#[test]
fn a_failed_build_says_why() {
    let sys = System::new();
    sys.recipe(
        "bad",
        "1",
        "",
        "echo first; echo the actual problem >&2; false; echo unreachable",
    );
    let err = sys.fails(&["-B", "bad"]);
    assert!(
        err.contains("building bad failed (exit status: 1)"),
        "{err}"
    );
    assert!(
        err.contains("the actual problem") && !err.contains("unreachable"),
        "{err}"
    );
    assert!(
        sys.read("var/tmp/pacdog/build/bad/build.log")
            .contains("first")
    );
    assert!(!sys.exists("var/cache/pacdog/packages/bad-1-1.pkg.tar.zst"));

    sys.recipe("lib", "1", "", "mkdir -p $PKGDIR/lib; touch $PKGDIR/lib/x");
    assert!(
        sys.fails(&["-B", "lib"])
            .contains("install into /usr/lib instead")
    );
}

/// Some programs keep data behind the end of the ELF file, and strip would remove it.
#[test]
fn attached_data_survives() {
    let sys = System::new();
    let build = "mkdir -p $PKGDIR/usr/bin; cp /usr/bin/true $PKGDIR/usr/bin/x; \
                 printf attached >> $PKGDIR/usr/bin/x";
    sys.recipe("x", "1", "", build);
    sys.ok(&["-B", "x"]);
    let path = sys.root("var/cache/pacdog/packages/x-1-1.pkg.tar.zst");
    let tar = std::process::Command::new("tar")
        .args(["-xOf", path.to_str().unwrap(), "usr/bin/x"])
        .output()
        .unwrap();
    assert!(tar.stdout.ends_with(b"attached"));
}

#[test]
fn options_and_tests() {
    let sys = System::new();
    let toml = "[options.shiny]\ndefault = true\n[options.tests]\n";
    let build = "mkdir -p $PKGDIR/usr; echo \"shiny=$PACDOG_OPT_SHINY\" > $PKGDIR/usr/opts";
    sys.recipe("opts", "1", toml, build);
    fs::write(sys.repo("opts/check"), "echo the check failed; exit 3").unwrap();
    sys.ok(&["-B", "opts"]);

    // Same version, other options: the cached package doesn't count.
    sys.config("[package.opts.options]\nshiny = false");
    assert!(sys.ok(&["-B", "opts"]).contains("Building opts"));
    let path = sys.root("var/cache/pacdog/packages/opts-1-1.pkg.tar.zst");
    assert!(sys.ok(&["-Qip", path.to_str().unwrap()]).contains("-shiny"));

    sys.config("[options]\ntests = true");
    assert!(sys.fails(&["-Bf", "opts"]).contains("the check failed"));
}

#[test]
fn sources() {
    let sys = System::new();
    // A tarball with one directory in it, which the build should start in.
    let dir = sys.tmp.path().join("demo-2.0");
    fs::create_dir(&dir).unwrap();
    fs::write(dir.join("data"), "from the tarball\n").unwrap();
    let tarball = sys.tmp.path().join("demo.tar.gz");
    let tar = std::process::Command::new("tar")
        .args([
            "-czf",
            tarball.to_str().unwrap(),
            "-C",
            sys.tmp.path().to_str().unwrap(),
        ])
        .arg("demo-2.0")
        .status()
        .unwrap();
    assert!(tar.success());
    let body = fs::read(&tarball).unwrap();
    let hash = sha256(&body);
    let url = serve(body, 1);

    let build = "test $PWD = /build/src/demo-2.0; cat ../fix.txt >> data\n\
                 mkdir -p $PKGDIR/usr; cp data $PKGDIR/usr/";
    let toml = format!(
        "[[source]]\nurl = '{url}/demo-{{version}}.tar.gz'\nsha256 = '{hash}'\n\
         [[source]]\nfile = 'fix.txt'\nsha256 = '{}'",
        sha256(b"fixed\n")
    );
    sys.recipe("demo", "2.0", &toml, build);
    fs::write(sys.repo("demo/fix.txt"), "fixed\n").unwrap();
    assert!(
        sys.ok(&["-B", "demo"])
            .contains("downloaded demo-2.0.tar.gz")
    );
    // The server is gone by now, so this has to come from the cache.
    sys.ok(&["-Bf", "demo"]);

    fs::write(sys.repo("demo/fix.txt"), "tampered\n").unwrap();
    assert!(
        sys.fails(&["-Bf", "demo"])
            .contains("doesn't match its checksum")
    );
    assert!(sys.fails(&["-Bl"]).contains("fix.txt has changed"));
}

#[test]
fn rust_crates() {
    let sys = System::new();
    let top = sys.tmp.path();
    fs::create_dir(top.join("demo-1.0+x")).unwrap();
    fs::write(top.join("demo-1.0+x/lib.rs"), "// demo\n").unwrap();
    let archive = top.join("demo.crate");
    let tar = std::process::Command::new("tar")
        .arg("-czf")
        .arg(&archive)
        .arg("-C")
        .args([top, "demo-1.0+x".as_ref()])
        .status()
        .unwrap();
    assert!(tar.success());
    let body = fs::read(&archive).unwrap();
    let hash = sha256(&body);
    // As if it had been downloaded before.
    let cache = sys.root("var/cache/pacdog/sources");
    fs::create_dir_all(&cache).unwrap();
    fs::write(cache.join(format!("{hash}-demo-1.0+x.crate")), body).unwrap();

    let build = "test $PWD = $SRCDIR; mkdir -p $PKGDIR/usr\n\
                 cp vendor/demo-1.0+x/{lib.rs,.cargo-checksum.json} .cargo/config.toml $PKGDIR/usr/";
    sys.recipe("app", "1", "crates = 'Cargo.lock'", build);
    assert!(sys.fails(&["-B", "app"]).contains("Cargo.lock"));
    let lock = format!(
        "version = 4\n[[package]]\nname = 'app'\nversion = '1.0.0'\n\
         [[package]]\nname = 'demo'\nversion = '1.0+x'\nchecksum = '{hash}'\n\
         source = 'registry+https://github.com/rust-lang/crates.io-index'\n"
    );
    fs::write(sys.repo("app/Cargo.lock"), lock).unwrap();
    assert!(sys.ok(&["-Si", "app"]).contains("1 from Cargo.lock"));
    sys.ok(&["-S", "app"]);
    assert_eq!(sys.read("usr/lib.rs"), "// demo\n");
    let checksum = format!("{{\"files\":{{}},\"package\":\"{hash}\"}}");
    assert_eq!(sys.read("usr/.cargo-checksum.json"), checksum);
    let config = sys.read("usr/config.toml");
    assert!(
        config.contains("directory = \"/build/src/vendor\""),
        "{config}"
    );
}

#[test]
fn go_modules() {
    let sys = System::new();
    let body = b"module example.org/Demo\n";
    let hash = sha256(body);
    // As if it had been downloaded before.
    let cache = sys.root("var/cache/pacdog/sources");
    fs::create_dir_all(&cache).unwrap();
    let file = format!("{hash}-example.org+!demo@v1.0.0.mod");
    fs::write(cache.join(file), body).unwrap();

    let build = "test $PWD = $SRCDIR; mkdir -p $PKGDIR/usr; echo $GOPROXY > $PKGDIR/usr/proxy\n\
                 cp modules/example.org/!demo/@v/v1.0.0.mod $PKGDIR/usr/go.mod";
    sys.recipe("app", "1", "modules = 'go.modules'", build);
    assert!(sys.fails(&["-B", "app"]).contains("go.modules"));
    let list = sys.repo("app/go.modules");
    fs::write(&list, format!("{hash}  ../../etc/passwd\n")).unwrap();
    assert!(sys.fails(&["-B", "app"]).contains("is not a Go module"));
    fs::write(&list, format!("{hash}  example.org/!demo/@v/v1.0.0.mod\n")).unwrap();
    assert!(sys.ok(&["-Si", "app"]).contains("1 from go.modules"));
    sys.ok(&["-S", "app"]);
    assert_eq!(sys.read("usr/go.mod").as_bytes(), body);
    assert_eq!(sys.read("usr/proxy"), "file:///build/src/modules\n");
}

#[test]
fn wrong_download_is_thrown_away() {
    let sys = System::new();
    let url = serve(b"evil".to_vec(), 1);
    let toml = format!(
        "[[source]]\nurl = '{url}/x.txt'\nsha256 = '{}'",
        sha256(b"good")
    );
    sys.recipe("x", "1", &toml, HELLO);
    let err = sys.fails(&["-B", "x"]);
    assert!(
        err.contains(&sha256(b"good")) && err.contains(&sha256(b"evil")),
        "{err}"
    );
    let left = fs::read_dir(sys.root("var/cache/pacdog/sources"))
        .unwrap()
        .count();
    assert_eq!(left, 0);
}

#[test]
fn lint() {
    let sys = System::new();
    sys.recipe("good", "1", "", "true");
    assert!(sys.ok(&["-Bl"]).contains("1 recipes, 0 problems"));
    sys.recipe("bad", "1", "deps = ['nope']", "if then");
    let err = sys.fails(&["-Bl"]);
    assert!(err.contains("no recipe for its dependency 'nope'"), "{err}");
    assert!(err.contains("syntax error"), "{err}");
}
