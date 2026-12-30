//! Shows what the library reports while it works.

use std::io::{self, IsTerminal, Write};
use std::time::{Duration, Instant};

use pacdog_core::event::Event;

use crate::daim;
use crate::ui::{self, Color, paint, say};

const BAR: usize = 30;

pub struct Progress {
    terminal: bool,
    daim: bool,
    drawn: Option<Instant>,
}

impl Progress {
    pub fn new(daim: bool) -> Self {
        Progress {
            terminal: io::stdout().is_terminal(),
            daim,
            drawn: None,
        }
    }

    pub fn handle(&mut self, event: Event) {
        if !matches!(event, Event::Download { .. }) {
            self.clear();
        }
        match event {
            Event::Download { file, done, total } => self.download(file, done, total),
            Event::Downloaded { file } => say!("  downloaded {file}"),
            Event::Building { name, evr } => heading(format!("Building {name} {evr}")),
            Event::Output(bytes) => {
                let _ = io::stdout().write_all(bytes);
            }
            Event::Packaged { name, path } => {
                let size = path.metadata().map_or(0, |m| m.len());
                say!("  packaged {name} ({})", ui::size(size));
            }
            Event::Installing { name, from, to } => match from {
                Some(from) if from != to => say!("  installing {name} {to} (was {from})"),
                _ => say!("  installing {name} {to}"),
            },
            Event::Removing { name } => say!("  removing {name}"),
            Event::Hook { description } => say!("  {description}"),
            Event::Note(text) => say!("  {text}"),
            Event::Warning(text) => ui::warn(text),
        }
    }

    fn download(&mut self, file: &str, done: u64, total: Option<u64>) {
        let recent = |t: Instant| t.elapsed() < Duration::from_millis(60);
        if !self.terminal || self.drawn.is_some_and(recent) {
            return;
        }
        self.drawn = Some(Instant::now());
        let line = match total.filter(|t| *t > 0) {
            Some(total) => {
                let fraction = done as f64 / total as f64;
                let bar = self.bar(fraction);
                format!("{:>10} [{bar}] {:>3.0}%", ui::size(total), fraction * 100.0)
            }
            None => format!("{:>10}", ui::size(done)),
        };
        // \x1b[K clears what's left of the previous line.
        let _ = write!(io::stdout(), "\r  {file:<32} {line}\x1b[K");
        let _ = io::stdout().flush();
    }

    fn bar(&self, fraction: f64) -> String {
        if self.daim {
            return daim::bar(fraction, BAR);
        }
        let full = (fraction.clamp(0.0, 1.0) * BAR as f64) as usize;
        format!("{}{}", "#".repeat(full), "-".repeat(BAR - full))
    }

    /// Removes the progress line, so ordinary output can follow.
    fn clear(&mut self) {
        if self.drawn.take().is_some() {
            let _ = write!(io::stdout(), "\r\x1b[K");
        }
    }
}

pub fn heading(text: impl std::fmt::Display) {
    say!("{} {}", paint(Color::Blue, "::"), paint(Color::Bold, text));
}
