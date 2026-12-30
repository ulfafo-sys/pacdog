//! Path patterns for hooks and `--overwrite`. `*` and `?` stay within one directory, `**` doesn't.

use std::os::unix::ffi::OsStrExt;

use crate::types::RelPath;

pub fn matches(pattern: &str, path: &RelPath) -> bool {
    // People will write absolute paths, and it's clear what they mean.
    let pattern = pattern.strip_prefix('/').unwrap_or(pattern);
    go(pattern.as_bytes(), path.as_path().as_os_str().as_bytes())
}

fn go(pattern: &[u8], path: &[u8]) -> bool {
    match pattern {
        [] => path.is_empty(),
        [b'*', b'*', rest @ ..] => {
            // `a/**/b` also matches `a/b`.
            let skip_slash = rest.strip_prefix(b"/").is_some_and(|rest| go(rest, path));
            skip_slash || (0..=path.len()).any(|i| go(rest, &path[i..]))
        }
        [b'*', rest @ ..] => {
            let end = path.iter().position(|&c| c == b'/').unwrap_or(path.len());
            (0..=end).any(|i| go(rest, &path[i..]))
        }
        [b'?', rest @ ..] => matches!(path, [c, tail @ ..] if *c != b'/' && go(rest, tail)),
        [c, rest @ ..] => matches!(path, [d, tail @ ..] if c == d && go(rest, tail)),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn patterns() {
        let check = |pattern, path| matches(pattern, &RelPath::new(path).unwrap());
        assert!(check("usr/lib/*.so", "usr/lib/libz.so"));
        assert!(check("/usr/lib/*.so", "usr/lib/libz.so"));
        assert!(!check("usr/lib/*.so", "usr/lib/sub/libz.so"));
        assert!(check("usr/lib/**", "usr/lib/sub/libz.so"));
        assert!(check("usr/**/*.so", "usr/lib/sub/libz.so"));
        assert!(check("usr/**/libz.so", "usr/libz.so"));
        assert!(check("**", "anything/at/all"));
        assert!(check("etc/?.conf", "etc/a.conf"));
        assert!(!check("etc/?.conf", "etc/ab.conf"));
        assert!(!check("usr", "usr/lib"));
    }
}
