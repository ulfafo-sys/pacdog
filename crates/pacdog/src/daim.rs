//! Daim, the dog behind the name. Everything about him lives in this file, so it's the place to
//! add to. Plain ASCII only: the Linux console can't draw much else.

/// Printed by `pacdog -V`.
pub const PORTRAIT: &str = r#"
     __
  __/o \________________  /
 (_____                 \/
       |  ____________  |
       |_|_|        |_|_|
"#;

/// A progress bar where Daim runs along and eats the treats: `[  ~nn:3 o  o  o ]`. Turned on with
/// `i_love_daim = true` in the config.
pub fn bar(fraction: f64, width: usize) -> String {
    const STRIDES: [&str; 2] = ["~nn:3", "~uu:3"];
    let dog = STRIDES[0].len();
    let track = width.saturating_sub(dog);
    let at = (fraction.clamp(0.0, 1.0) * track as f64) as usize;

    let mut out = " ".repeat(at);
    out.push_str(STRIDES[at % 2]);
    // Treats stay where they are, so he really does run over them.
    out.extend((at + dog..track + dog).map(|i| if i % 3 == 1 { 'o' } else { ' ' }));
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn he_runs_and_eats() {
        for i in 0..=20 {
            assert_eq!(bar(i as f64 / 20.0, 30).len(), 30);
        }
        let treats = |f| bar(f, 30).matches('o').count();
        assert!(treats(0.0) > treats(0.5));
        assert_eq!(treats(1.0), 0);
        assert!(bar(1.0, 30).ends_with(":3"));
    }
}
