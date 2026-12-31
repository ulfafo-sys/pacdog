//! Go modules. Upstream's `go.sum` lists them, but with a hash of what's inside each archive and not
//! of the archive itself. So a recipe has its own list, in the format of `sha256sum`:
//! `modules = "go.modules"`. The modules are downloaded with the other sources, and go finds them
//! in `src/modules` without a network. It then compares them with `go.sum` as well.

use std::fs;
use std::path::Path;

use crate::recipe::{Origin, Source, Vendored};
use crate::types::Sha256;

pub const PROXY: &str = "https://proxy.golang.org/";

/// Puts modules where go looks for them. Takes the file and its path at the proxy for each of them.
/// Runs in the sandbox, in `src/`.
pub(crate) const UNPACK: &str = r#"
while [ $# -gt 0 ]; do
    mkdir -p "modules/${2%/*}"
    cp --no-preserve=mode "$1" "modules/$2"
    shift 2
done
"#;

/// The modules in a recipe's list, as sources.
pub fn read(path: &Path) -> Result<Vec<Source>, String> {
    let text = fs::read_to_string(path).map_err(|e| format!("{}: {e}", path.display()))?;
    parse(&text).map_err(|e| format!("{}: {e}", path.display()))
}

fn parse(text: &str) -> Result<Vec<Source>, String> {
    let mut sources = Vec::new();
    for line in text.lines().filter(|l| !l.trim().is_empty()) {
        let (sha256, path) = line
            .split_once("  ")
            .ok_or_else(|| format!("'{line}' is not a checksum and a path"))?;
        let sha256: Sha256 = sha256
            .parse()
            .map_err(|_| format!("'{sha256}' is not a checksum"))?;
        if !is_module(path) {
            return Err(format!("'{path}' is not a Go module"));
        }
        sources.push(Source {
            origin: Origin::Url(format!("{PROXY}{path}")),
            filename: path.replace("/@v/", "@").replace('/', "+"),
            sha256,
            sig: None,
            extract: false,
            vendored: Some(Vendored::Module),
        });
    }
    Ok(sources)
}

/// `example.org/name/@v/v1.2.3.zip` or `.mod`, with capital letters written as `!x`.
fn is_module(path: &str) -> bool {
    let ok = |c: char| c.is_ascii_lowercase() || c.is_ascii_digit() || "_-.+~!".contains(c);
    let part = |s: &str| !s.is_empty() && !s.starts_with(['.', '-']) && s.chars().all(ok);
    path.split_once("/@v/").is_some_and(|(module, file)| {
        module.split('/').all(part)
            && part(file)
            && [".zip", ".mod"].iter().any(|e| file.ends_with(e))
    })
}

/// The paths at the proxy of everything in a `go.sum`.
pub fn paths(go_sum: &str) -> Result<Vec<String>, String> {
    let mut paths = Vec::new();
    for line in go_sum.lines().filter(|l| !l.trim().is_empty()) {
        let mut words = line.split_whitespace();
        let (Some(module), Some(version)) = (words.next(), words.next()) else {
            return Err(format!("'{line}' doesn't belong in a go.sum"));
        };
        let (version, kind) = match version.strip_suffix("/go.mod") {
            Some(version) => (version, "mod"),
            None => (version, "zip"),
        };
        let path = escape(&format!("{module}/@v/{version}.{kind}"));
        if !is_module(&path) {
            return Err(format!("'{module} {version}' is not a Go module"));
        }
        paths.push(path);
    }
    Ok(paths)
}

/// The proxy has to work on file systems that don't tell `A` from `a`.
fn escape(path: &str) -> String {
    let mut out = String::new();
    for c in path.chars() {
        if c.is_ascii_uppercase() {
            out.push('!');
        }
        out.push(c.to_ascii_lowercase());
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn go_sum() {
        let sum = "github.com/ALTree/bigfloat v0.3.0 h1:x=\n\
                   github.com/ALTree/bigfloat v0.3.0/go.mod h1:y=\n";
        let path = "github.com/!a!l!tree/bigfloat/@v/v0.3.0";
        let found = paths(sum).unwrap();
        assert_eq!(found, [format!("{path}.zip"), format!("{path}.mod")]);
        assert!(paths("github.com/x").is_err());
        assert!(paths("../../etc v1 h1:x=").is_err());
    }

    #[test]
    fn lists() {
        let hash = "ab".repeat(32);
        let list = format!("{hash}  github.com/!a!l!tree/bigfloat/@v/v0.3.0.zip\n");
        let sources = parse(&list).unwrap();
        assert_eq!(sources.len(), 1);
        assert_eq!(
            sources[0].filename,
            "github.com+!a!l!tree+bigfloat@v0.3.0.zip"
        );
        let url = format!("{PROXY}github.com/!a!l!tree/bigfloat/@v/v0.3.0.zip");
        assert_eq!(sources[0].origin, Origin::Url(url));
        for bad in [
            "x  a.org/b/@v/v1.zip".to_owned(),
            format!("{hash}  a.org/../b/@v/v1.zip"),
            format!("{hash}  a.org/b/v1.zip"),
            format!("{hash}  a.org/b/@v/v1.tar"),
            format!("{hash}  a.org/b/@v/../v1.zip"),
            format!("{hash} a.org/b/@v/v1.zip"),
        ] {
            assert!(parse(&bad).is_err(), "{bad}");
        }
    }
}
