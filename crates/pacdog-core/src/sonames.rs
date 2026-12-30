//! Which installed packages can still find the libraries they were linked against.

use std::collections::{BTreeMap, BTreeSet};

use crate::db::Installed;
use crate::meta::PkgInfo;
use crate::types::PkgName;

/// Every program uses these, so recipes don't list the packages they come from.
const TOOLCHAIN: [&str; 2] = ["glibc", "gcc"];
const TOOLCHAIN_LIBS: [&str; 10] = [
    "ld-linux-",
    "libc.so",
    "libm.so",
    "libdl.so",
    "libpthread.so",
    "librt.so",
    "libresolv.so",
    "libgcc_s.so",
    "libstdc++.so",
    "libatomic.so",
];

/// Packages that need a library that has been replaced by an incompatible version, and which
/// libraries those are. Rebuilding them fixes it.
///
/// `on_disk` says whether a library that no package provides is there anyway, not counting old
/// libraries that are only kept until their users are rebuilt.
pub fn broken(
    installed: &Installed,
    on_disk: impl Fn(&str) -> bool,
) -> BTreeMap<PkgName, Vec<String>> {
    installed
        .values()
        .map(|m| (m.pkg.name.clone(), stale(&m.pkg, installed, &on_disk)))
        .filter(|(_, gone)| !gone.is_empty())
        .collect()
}

/// The libraries `info` needs that have been replaced by an incompatible version.
pub fn stale(info: &PkgInfo, installed: &Installed, on_disk: impl Fn(&str) -> bool) -> Vec<String> {
    let provided = provided(installed);
    // A library that's simply missing isn't fixed by a rebuild. A different version of it being
    // around is the sign of an upgrade.
    let replaced = |soname: &str| provided.iter().any(|p| stem(p) == stem(soname));
    let is_stale = |s: &&String| !provided.contains(s.as_str()) && replaced(s) && !on_disk(s);
    info.sonames_needed
        .iter()
        .filter(is_stale)
        .cloned()
        .collect()
}

pub fn provided(installed: &Installed) -> BTreeSet<&str> {
    let all = installed.values().flat_map(|m| &m.pkg.sonames_provided);
    all.map(String::as_str).collect()
}

/// Whether a package other than `except` needs `soname`, and only `except` provides it.
pub fn needed_from(installed: &Installed, except: &PkgName, soname: &str) -> bool {
    let has = |list: &[String]| list.iter().any(|s| s == soname);
    let mut others = installed.values().filter(|m| m.pkg.name != *except);
    others.clone().any(|m| has(&m.pkg.sonames_needed))
        && !others.any(|m| has(&m.pkg.sonames_provided))
}

/// Compares what a freshly built package links against with the dependencies it declares.
pub fn undeclared(
    info: &PkgInfo,
    installed: &Installed,
    on_disk: impl Fn(&str) -> bool,
) -> Vec<String> {
    let mut problems = Vec::new();
    for soname in &info.sonames_needed {
        let provider = installed
            .values()
            .find(|m| m.pkg.sonames_provided.contains(soname));
        match provider {
            Some(p) => {
                let implied = TOOLCHAIN.contains(&p.pkg.name.as_str()) || p.pkg.name == info.name;
                if !implied && !info.deps.iter().any(|d| p.pkg.answers_to(d)) {
                    problems.push(format!(
                        "{} links against {soname} from {}, which isn't in its deps",
                        info.name, p.pkg.name
                    ));
                }
            }
            None => {
                let implied = TOOLCHAIN_LIBS.iter().any(|lib| soname.starts_with(lib));
                if !implied && !on_disk(soname) {
                    problems.push(format!(
                        "{} links against {soname}, which nothing installed provides",
                        info.name
                    ));
                }
            }
        }
    }
    problems
}

/// The name without the version: `libicuuc.so.75` and `libicuuc.so.76` are both `libicuuc`, and
/// `libbfd-2.47.so` is `libbfd`.
fn stem(soname: &str) -> &str {
    let base = soname.split(".so").next().unwrap_or(soname);
    match base.rsplit_once('-') {
        Some((name, version)) if version.starts_with(|c: char| c.is_ascii_digit()) => name,
        _ => base,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::meta::tests::meta;

    fn system(packages: &[(&str, &[&str], &[&str])]) -> Installed {
        let make = |(name, provided, needed): &(&str, &[&str], &[&str])| {
            let mut m = meta(name, "1");
            m.pkg.sonames_provided = provided.iter().map(|s| s.to_string()).collect();
            m.pkg.sonames_needed = needed.iter().map(|s| s.to_string()).collect();
            (m.pkg.name.clone(), m)
        };
        packages.iter().map(make).collect()
    }

    #[test]
    fn finds_what_an_upgrade_broke() {
        let sys = system(&[
            ("icu", &["libicuuc.so.76"], &[]),
            ("old", &[], &["libicuuc.so.75", "libc.so.6"]),
            ("new", &[], &["libicuuc.so.76"]),
            ("vendor", &[], &["libproprietary.so.1"]),
        ]);
        let found = broken(&sys, |_| false);
        assert_eq!(found.len(), 1);
        assert_eq!(found["old"], ["libicuuc.so.75"]);
        // The untracked base system still has the old one.
        assert!(broken(&sys, |s| s == "libicuuc.so.75").is_empty());
    }

    #[test]
    fn stems() {
        assert_eq!(stem("libicuuc.so.75"), "libicuuc");
        assert_eq!(stem("libbfd-2.47.so"), "libbfd");
        assert_eq!(stem("libgtk-x11-2.0.so.0"), "libgtk-x11");
        assert_eq!(stem("libstdc++.so.6"), "libstdc++");
    }

    #[test]
    fn undeclared_links() {
        let sys = system(&[
            ("openssl", &["libssl.so.4"], &[]),
            ("glibc", &["libc.so.6"], &[]),
        ]);
        let mut app = meta("app", "1").pkg;
        app.sonames_needed = ["libssl.so.4", "libc.so.6", "libstdc++.so.6", "libidn2.so.0"]
            .map(String::from)
            .into();
        let problems = undeclared(&app, &sys, |_| false);
        assert_eq!(problems.len(), 2, "{problems:?}");
        assert!(problems[0].contains("libssl.so.4 from openssl"));
        assert!(problems[1].contains("libidn2.so.0, which nothing"));
        app.deps.push("openssl".parse().unwrap());
        assert_eq!(undeclared(&app, &sys, |_| false).len(), 1);
    }
}
