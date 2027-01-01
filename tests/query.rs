//! `-Q`, `-Si` and `-Ss` against a database written by hand.

use std::fs;

use crate::common::System;

const HELLO: &str = "2cf24dba5fb0a30e26e83b2ac5b9e29e1b161e5c1fa7425e73043362938b9824";

fn system() -> System {
    let sys = System::new();
    let entry = |name: &str, meta: &str, files: &str| {
        let dir = sys.root("var/lib/pacdog/local").join(name);
        fs::create_dir_all(&dir).unwrap();
        let rest = "release = 1\nepoch = 0\nsummary = 'x'\nurl = ''\nlicense = []\nsize = 5\n\
                    installed = 2026-12-18T21:04:00Z\nbuilt = 2026-12-18T20:58:12Z\nconflicts = []\n\
                    sonames_provided = []\nsonames_needed = []\n";
        let options = "[options]\nstatic = false\n";
        let text = format!("name = '{name}'\n{meta}\n{rest}{options}");
        fs::write(dir.join("meta.toml"), text).unwrap();
        fs::write(dir.join("files"), files).unwrap();
    };
    entry(
        "zlib",
        "version = '1.3.1'\nreason = 'dependency'\ndeps = []\nprovides = ['libz']\nbackup = ['etc/z.conf']",
        &format!(
            "f\t0644\t0:0\t{HELLO}\tetc/z.conf\nd\t0755\t0:0\t-\tusr/lib\n\
             f\t0644\t0:0\t{HELLO}\tusr/lib/libz.so.1.3.1\nl\t-\t0:0\tlibz.so.1.3.1\tusr/lib/libz.so\n"
        ),
    );
    entry(
        "curl",
        "version = '8.0'\nreason = 'explicit'\ndeps = ['libz']\nprovides = []\nbackup = []",
        &format!("f\t0755\t0:0\t{HELLO}\tusr/bin/curl\n"),
    );
    entry(
        "orphan",
        "version = '1'\nreason = 'dependency'\ndeps = []\nprovides = []\nbackup = []",
        "",
    );
    for file in ["etc/z.conf", "usr/lib/libz.so.1.3.1", "usr/bin/curl"] {
        fs::write(sys.root(file), "hello").unwrap();
    }
    std::os::unix::fs::symlink("libz.so.1.3.1", sys.root("usr/lib/libz.so")).unwrap();
    sys.recipe("zlib", "1.3.2", "deps = []", "");
    sys.recipe(
        "curl",
        "8.0",
        "deps = ['zlib']\n[options.ssl]\ndefault = true\ndeps = ['openssl']",
        "",
    );
    sys
}

#[test]
fn listing_and_filters() {
    let sys = system();
    assert_eq!(sys.ok(&["-Q"]), "curl 8.0-1\norphan 1-1\nzlib 1.3.1-1\n");
    assert_eq!(sys.ok(&["-Q", "zlib"]), "zlib 1.3.1-1\n");
    assert_eq!(sys.ok(&["-Qqe"]), "curl\n");
    assert_eq!(sys.ok(&["-Qqd"]), "orphan\nzlib\n");
    // curl needs zlib through the virtual name libz, so only orphan is unneeded.
    assert_eq!(sys.ok(&["-Qqdt"]), "orphan\n");
    assert_eq!(sys.ok(&["-Qqm"]), "orphan\n");
    assert!(
        sys.fails(&["-Q", "nope"])
            .contains("'nope' is not installed")
    );
    sys.fails(&["-Qqem"]);
}

#[test]
fn searching_installed_packages() {
    let sys = system();
    assert_eq!(sys.ok(&["-Qs", "LIB$"]), "zlib 1.3.1-1\n    x\n");
    assert_eq!(sys.ok(&["-Qqs", "^(curl|z)"]), "curl\nzlib\n");
    // Every word has to match, but the description counts too.
    assert_eq!(sys.ok(&["-Qqs", "^x$", "l"]), "curl\nzlib\n");
    assert_eq!(sys.ok(&["-Qqse", "l"]), "curl\n");
    sys.fails(&["-Qs", "^lib"]);
    assert!(
        sys.fails(&["-Qs", "(z"])
            .contains("'(z' isn't a valid regular expression")
    );
    assert_eq!(sys.ok(&["-Ssq", "^c.*l$"]), "curl\n");
}

#[test]
fn info_files_owner() {
    let sys = system();
    let info = sys.ok(&["-Qi", "zlib"]);
    assert!(info.contains("Version       : 1.3.1-1"), "{info}");
    assert!(info.contains("Required By   : curl"), "{info}");
    assert!(info.contains("-static"), "{info}");
    assert!(sys.ok(&["-Ql", "zlib"]).contains("root/usr/lib/libz.so\n"));

    // By bare name, by path, and through the /lib symlink.
    assert!(sys.ok(&["-Qo", "curl"]).contains("owned by curl"));
    let lib = sys.root("lib/libz.so");
    assert_eq!(sys.ok(&["-Qqo", lib.to_str().unwrap()]), "zlib\n");
    let keep = sys.root("etc/.keep");
    assert!(
        sys.fails(&["-Qo", keep.to_str().unwrap()])
            .contains("no package owns")
    );
}

#[test]
fn checking_files() {
    let sys = system();
    sys.ok(&["-Qk", "zlib"]);
    fs::write(sys.root("etc/z.conf"), "my settings").unwrap();
    sys.ok(&["-Qk", "zlib"]);
    fs::write(sys.root("usr/lib/libz.so.1.3.1"), "corrupt").unwrap();
    fs::remove_file(sys.root("usr/lib/libz.so")).unwrap();
    let err = sys.fails(&["-Qk", "zlib"]);
    assert!(err.contains("libz.so.1.3.1 (modified)"), "{err}");
    assert!(err.contains("libz.so (missing)"), "{err}");
    // The test's curl is 0644, but the package says 0755.
    assert!(sys.fails(&["-Qk", "curl"]).contains("wrong permissions"));
}

#[test]
fn recipes() {
    let sys = system();
    assert_eq!(sys.ok(&["-Ssq", "package"]), "curl\nzlib\n");
    let found = sys.ok(&["-Ss", "ZLIB"]);
    assert!(
        found.contains("zlib 1.3.2-1 [installed: 1.3.1-1]"),
        "{found}"
    );
    sys.fails(&["-Ss", "nothing-like-this"]);
    let info = sys.ok(&["-Si", "curl"]);
    assert!(info.contains("Depends On    : openssl  zlib"), "{info}");

    // A broken recipe is only a problem for whoever asks for it.
    sys.recipe("bad", "1", "makedepends = ['x']", "");
    sys.ok(&["-Si", "curl"]);
    assert!(
        sys.fails(&["-Si", "bad"])
            .contains("unknown field `makedepends`")
    );
}

#[test]
fn version_has_the_dog() {
    assert!(System::new().ok(&["-V"]).contains("Daim"));
}
