//! Talking to the user.

use std::io::{self, IsTerminal, Write};

/// Prints a line. Unlike `println!`, a closed pipe isn't a panic: `pacdog -S x | head` must not
/// die halfway through an install.
macro_rules! say {
    ($($t:tt)*) => {{
        use std::io::Write;
        let _ = writeln!(std::io::stdout(), $($t)*);
    }};
}
pub(crate) use say;

#[derive(Clone, Copy)]
pub enum Color {
    Bold,
    Red,
    Green,
    Yellow,
    Blue,
}

/// Colours `text` if stdout is a terminal and `NO_COLOR` isn't set.
pub fn paint(color: Color, text: impl std::fmt::Display) -> String {
    paint_if(io::stdout().is_terminal(), color, text)
}

fn paint_if(terminal: bool, color: Color, text: impl std::fmt::Display) -> String {
    if !terminal || std::env::var_os("NO_COLOR").is_some_and(|v| !v.is_empty()) {
        return text.to_string();
    }
    let code = match color {
        Color::Bold => "1",
        Color::Red => "1;31",
        Color::Green => "1;32",
        Color::Yellow => "1;33",
        Color::Blue => "1;34",
    };
    format!("\x1b[{code}m{text}\x1b[0m")
}

pub fn warn(message: impl std::fmt::Display) {
    let label = paint_if(io::stderr().is_terminal(), Color::Yellow, "warning:");
    let _ = writeln!(io::stderr(), "{label} {message}");
}

pub fn error(message: impl std::fmt::Display) {
    let label = paint_if(io::stderr().is_terminal(), Color::Red, "error:");
    let _ = writeln!(io::stderr(), "{label} {message}");
}

/// One `Name : value` line of `-Qi` and `-Si`.
pub fn field(name: &str, value: impl std::fmt::Display) {
    say!("{} {value}", paint(Color::Bold, format!("{name:<14}:")));
}

pub fn list<T: ToString>(items: impl IntoIterator<Item = T>) -> String {
    let items: Vec<String> = items.into_iter().map(|i| i.to_string()).collect();
    if items.is_empty() {
        "none".into()
    } else {
        items.join("  ")
    }
}

pub fn size(bytes: u64) -> String {
    let mut value = bytes as f64;
    for unit in ["B", "KiB", "MiB"] {
        if value < 1024.0 {
            let digits = if unit == "B" { 0 } else { 1 };
            return format!("{value:.digits$} {unit}");
        }
        value /= 1024.0;
    }
    format!("{value:.1} GiB")
}

/// Asks a yes/no question where Enter means yes. No answer at all, as with input from
/// `/dev/null`, means no.
pub fn confirm(question: &str) -> bool {
    let _ = write!(
        io::stdout(),
        "{} {question} [Y/n] ",
        paint(Color::Blue, "::")
    );
    let _ = io::stdout().flush();
    let mut answer = String::new();
    match io::stdin().read_line(&mut answer) {
        Ok(n) if n > 0 => matches!(answer.trim().to_lowercase().as_str(), "" | "y" | "yes"),
        _ => {
            say!();
            false
        }
    }
}
