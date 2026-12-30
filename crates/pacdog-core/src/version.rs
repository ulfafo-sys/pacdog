//! Version comparison: a port of pacman's `rpmvercmp`.

use std::cmp::Ordering;

/// Compares two upstream versions the way pacman does. Epoch and release are handled by
/// [`Evr`](crate::types::Evr).
pub fn vercmp(a: &str, b: &str) -> Ordering {
    if a == b {
        return Ordering::Equal;
    }
    let (mut a, mut b) = (a.as_bytes(), b.as_bytes());

    while !a.is_empty() && !b.is_empty() {
        let (sep_a, rest_a) = split(a, |c| !c.is_ascii_alphanumeric());
        let (sep_b, rest_b) = split(b, |c| !c.is_ascii_alphanumeric());
        (a, b) = (rest_a, rest_b);
        if a.is_empty() || b.is_empty() {
            break;
        }
        // More separators is newer: `2___a` > `2_a`, and `2.0.a` > `2.0a`.
        if sep_a.len() != sep_b.len() {
            return sep_a.len().cmp(&sep_b.len());
        }

        let numeric = a[0].is_ascii_digit();
        let same_kind = |c: u8| {
            if numeric {
                c.is_ascii_digit()
            } else {
                c.is_ascii_alphabetic()
            }
        };
        let (seg_a, rest_a) = split(a, same_kind);
        let (seg_b, rest_b) = split(b, same_kind);
        if seg_b.is_empty() {
            // One is a number and the other a word, and the number is newer.
            return if numeric {
                Ordering::Greater
            } else {
                Ordering::Less
            };
        }
        let order = if numeric {
            // Without leading zeros, a longer number is a bigger one. No integer parsing, so
            // versions like 20261231235959999999 can't overflow.
            let (_, a) = split(seg_a, |c| c == b'0');
            let (_, b) = split(seg_b, |c| c == b'0');
            a.len().cmp(&b.len()).then_with(|| a.cmp(b))
        } else {
            seg_a.cmp(seg_b)
        };
        if order.is_ne() {
            return order;
        }
        (a, b) = (rest_a, rest_b);
    }

    // One side ran out. Leftover letters mean a pre-release (`1.0rc1` < `1.0`), and anything else
    // left over means a longer, newer version (`1.0.1` > `1.0`).
    let starts_with_letter = |s: &[u8]| s.first().is_some_and(u8::is_ascii_alphabetic);
    match (a.is_empty(), b.is_empty()) {
        (true, true) => Ordering::Equal,
        (true, false) if !starts_with_letter(b) => Ordering::Less,
        _ if starts_with_letter(a) => Ordering::Less,
        _ => Ordering::Greater,
    }
}

/// Splits off the leading bytes that match `pred`.
fn split(s: &[u8], pred: impl Fn(u8) -> bool) -> (&[u8], &[u8]) {
    s.split_at(s.iter().position(|&c| !pred(c)).unwrap_or(s.len()))
}

#[cfg(test)]
mod tests {
    use super::*;
    use proptest::prelude::*;

    /// The cases from pacman's vercmptest.sh that don't involve an epoch or a release.
    #[test]
    fn pacman_vectors() {
        use Ordering::*;
        let cases = [
            ("1.5.0", "1.5.0", Equal),
            ("1.5.1", "1.5.0", Greater),
            ("1.5.1", "1.5", Greater),
            ("1.5b", "1.5", Less),
            ("1.5b", "1.5.1", Less),
            ("1.0a", "1.0alpha", Less),
            ("1.0alpha", "1.0b", Less),
            ("1.0b", "1.0beta", Less),
            ("1.0beta", "1.0rc", Less),
            ("1.0rc", "1.0", Less),
            ("1.5.a", "1.5", Greater),
            ("1.5.b", "1.5.a", Greater),
            ("1.5.1", "1.5.b", Greater),
            ("2.0", "2_0", Equal),
            ("2.0_a", "2_0.a", Equal),
            ("2.0a", "2.0.a", Less),
            ("2___a", "2_a", Greater),
        ];
        for (a, b, want) in cases {
            assert_eq!(vercmp(a, b), want, "{a} vs {b}");
            assert_eq!(vercmp(b, a), want.reverse(), "{b} vs {a}");
        }
    }

    #[test]
    fn manpage_order() {
        for list in [
            &[
                "1.0a", "1.0alpha", "1.0b", "1.0beta", "1.0p", "1.0pre", "1.0rc", "1.0", "1.0.a",
                "1.0.1",
            ][..],
            &["1", "1.0", "1.1", "1.1.1", "1.2", "2.0", "3.0.0"][..],
        ] {
            for (i, a) in list.iter().enumerate() {
                for (j, b) in list.iter().enumerate() {
                    assert_eq!(vercmp(a, b), i.cmp(&j), "{a} vs {b}");
                }
            }
        }
    }

    #[test]
    fn numbers() {
        assert!(vercmp("1.10", "1.9").is_gt());
        assert!(vercmp("1.01", "1.1").is_eq());
        assert!(vercmp("2024.12.01", "2024.2.1").is_gt());
        assert!(vercmp("99999999999999999999999", "99999999999999999999998").is_gt());
    }

    /// Compares against pacman's own `vercmp`, on hosts that have it:
    /// `cargo test -- --ignored matches_pacman`
    #[test]
    #[ignore = "needs pacman's vercmp"]
    fn matches_pacman() {
        use proptest::strategy::ValueTree;
        let mut runner = proptest::test_runner::TestRunner::default();
        let version = "[0-2ab._+]{1,7}|[0-9]{1,2}(\\.[0-9]{1,2}){1,2}(a|b|rc|\\.r|_p)?[0-9]?";
        for _ in 0..5000 {
            let mut next = || version.new_tree(&mut runner).unwrap().current();
            let (a, b) = (next(), next());
            let out = std::process::Command::new("vercmp")
                .args([&a, &b])
                .output()
                .unwrap();
            let want: i32 = String::from_utf8_lossy(&out.stdout).trim().parse().unwrap();
            assert_eq!(vercmp(&a, &b) as i32, want.signum(), "{a} vs {b}");
        }
    }

    proptest! {
        #[test]
        fn antisymmetric(a in "[0-9ab._+]{0,8}", b in "[0-9ab._+]{0,8}") {
            prop_assert_eq!(vercmp(&a, &b), vercmp(&b, &a).reverse());
        }

        /// Real-looking versions only: rpmvercmp isn't transitive for strings like `1.` and `1._`.
        #[test]
        fn transitive(mut v in prop::collection::vec("[0-3](\\.[0-3]){0,2}((a|b|rc)[0-2]?)?", 3)) {
            v.sort_by(|a, b| vercmp(a, b));
            prop_assert!(vercmp(&v[0], &v[2]).is_le());
        }
    }
}
