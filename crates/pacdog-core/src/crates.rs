//! Rust crates. Upstream's `Cargo.lock` already lists every crate with its checksum, so a recipe
//! only has to name that file: `crates = "Cargo.lock"`. The crates are downloaded with the other
//! sources, and cargo finds them in `src/vendor` without a network.

use std::fs;
use std::path::Path;

use serde::Deserialize;

use crate::recipe::{Origin, Source, Vendored};
use crate::types::Sha256;

const CRATES_IO: [&str; 2] = [
    "registry+https://github.com/rust-lang/crates.io-index",
    "sparse+https://index.crates.io/",
];

/// Unpacks crates the way `cargo vendor` does. Takes the archive, the directory it makes and its
/// checksum for each of them. Runs in the sandbox, in `src/`.
pub(crate) const UNPACK: &str = r#"
mkdir -p vendor .cargo
while [ $# -gt 0 ]; do
    tar --no-same-owner -xzf "$1" -C vendor
    printf '{"files":{},"package":"%s"}' "$3" > "vendor/$2/.cargo-checksum.json"
    shift 3
done
cat > .cargo/config.toml << EOF
[source.crates-io]
replace-with = "vendored"

[source.vendored]
directory = "$PWD/vendor"

[net]
offline = true
EOF
"#;

#[derive(Deserialize)]
struct Lock {
    #[serde(default)]
    package: Vec<Package>,
}

#[derive(Deserialize)]
struct Package {
    name: String,
    version: String,
    source: Option<String>,
    checksum: Option<Sha256>,
}

/// The crates that a `Cargo.lock` lists, as sources.
pub fn read(path: &Path) -> Result<Vec<Source>, String> {
    let text = fs::read_to_string(path).map_err(|e| format!("{}: {e}", path.display()))?;
    parse(&text).map_err(|e| format!("{}: {e}", path.display()))
}

fn parse(text: &str) -> Result<Vec<Source>, String> {
    let lock: Lock = toml::from_str(text).map_err(|e| e.to_string())?;
    let mut sources = Vec::new();
    for Package {
        name,
        version,
        source,
        checksum,
    } in lock.package
    {
        // Without a source it's part of the program itself.
        let Some(source) = source else { continue };
        if !CRATES_IO.contains(&source.as_str()) {
            return Err(format!("{name} comes from {source}, not from crates.io"));
        }
        let sha256 = checksum.ok_or_else(|| format!("{name} has no checksum"))?;
        let ok = |c: char| c.is_ascii_alphanumeric() || "_-.+".contains(c);
        if [&name, &version]
            .iter()
            .any(|s| !s.starts_with(|c: char| c.is_ascii_alphanumeric()) || !s.chars().all(ok))
        {
            return Err(format!("'{name} {version}' is not a crate"));
        }
        sources.push(Source {
            origin: Origin::Url(format!(
                "https://static.crates.io/crates/{name}/{version}/download"
            )),
            filename: format!("{name}-{version}.crate"),
            sha256,
            sig: None,
            extract: false,
            vendored: Some(Vendored::Crate),
        });
    }
    Ok(sources)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn lock(source: &str, checksum: &str) -> String {
        format!(
            "version = 4\n[[package]]\nname = 'me'\nversion = '1.0.0'\n\
             [[package]]\nname = 'zstd-sys'\nversion = '2.0.1+zstd.1.5.6'\n{source}\n{checksum}\n"
        )
    }

    #[test]
    fn lock_files() {
        let from = format!("source = '{}'", CRATES_IO[0]);
        let sum = format!("checksum = '{}'", "ab".repeat(32));
        let crates = parse(&lock(&from, &sum)).unwrap();
        assert_eq!(crates.len(), 1);
        assert_eq!(crates[0].filename, "zstd-sys-2.0.1+zstd.1.5.6.crate");
        assert_eq!(
            crates[0].origin,
            Origin::Url(
                "https://static.crates.io/crates/zstd-sys/2.0.1+zstd.1.5.6/download".into()
            )
        );

        assert!(parse(&lock(&from, "")).unwrap_err().contains("no checksum"));
        let git = "source = 'git+https://example.org/x#123'";
        assert!(
            parse(&lock(git, ""))
                .unwrap_err()
                .contains("not from crates.io")
        );
        let evil = lock(&from, &sum).replace("zstd-sys", "../../etc");
        assert!(parse(&evil).unwrap_err().contains("is not a crate"));
    }
}
