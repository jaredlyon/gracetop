//! Colors (terminal 16-color palette) and fill characters. Color is never the only signal:
//! every ledger segment has its own fill char and every alert carries a symbol and a word.
//! Binding contract between UI modules: change only through the design doc.

use ratatui::style::{Color, Modifier, Style};

use crate::model::Level;

#[derive(Debug, Clone, Copy)]
pub struct Theme {
    pub color: bool,
}

/// Ledger segments in bar order.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Seg {
    Gpu,
    Apps,
    Shm,
    Kernel,
    Cache,
    Unaccounted,
    Free,
}

impl Seg {
    pub const ALL: [Seg; 7] = [
        Seg::Gpu,
        Seg::Apps,
        Seg::Shm,
        Seg::Kernel,
        Seg::Cache,
        Seg::Unaccounted,
        Seg::Free,
    ];
    pub fn fill(self) -> char {
        match self {
            Seg::Gpu => '█',
            Seg::Apps => '▓',
            Seg::Shm => '▞',
            Seg::Kernel => '▒',
            Seg::Cache => '░',
            Seg::Unaccounted => '?',
            Seg::Free => '·',
        }
    }
    pub fn label(self) -> &'static str {
        match self {
            Seg::Gpu => "GPU",
            Seg::Apps => "apps",
            Seg::Shm => "shm",
            Seg::Kernel => "kernel",
            Seg::Cache => "cache",
            Seg::Unaccounted => "unaccounted",
            Seg::Free => "free",
        }
    }
    fn color(self) -> Color {
        match self {
            Seg::Gpu => Color::Green,
            Seg::Apps => Color::Blue,
            Seg::Shm => Color::Magenta,
            Seg::Kernel => Color::Yellow,
            Seg::Cache => Color::Cyan,
            Seg::Unaccounted => Color::Red,
            Seg::Free => Color::DarkGray,
        }
    }
}

impl Theme {
    /// Color unless NO_COLOR is set (any value) or `--no-color` was passed.
    pub fn detect(force_no_color: bool) -> Theme {
        Theme {
            color: !force_no_color && std::env::var_os("NO_COLOR").is_none(),
        }
    }
    fn fg(&self, c: Color) -> Style {
        if self.color {
            Style::default().fg(c)
        } else {
            Style::default()
        }
    }
    pub fn seg(&self, s: Seg) -> Style {
        self.fg(s.color())
    }
    pub fn level(&self, l: Level) -> Style {
        match l {
            Level::Ok => self.fg(Color::Green),
            Level::Warn => self.fg(Color::Yellow).add_modifier(Modifier::BOLD),
            Level::Crit => self.fg(Color::Red).add_modifier(Modifier::BOLD),
        }
    }
    /// "" for Ok, "⚠ warn" / "✖ crit" otherwise.
    pub fn level_tag(l: Level) -> &'static str {
        match l {
            Level::Ok => "",
            Level::Warn => "⚠ warn",
            Level::Crit => "✖ crit",
        }
    }
    pub fn title(&self) -> Style {
        self.fg(Color::Cyan).add_modifier(Modifier::BOLD)
    }
    pub fn dim(&self) -> Style {
        if self.color {
            Style::default().fg(Color::DarkGray)
        } else {
            Style::default().add_modifier(Modifier::DIM)
        }
    }
    pub fn text(&self) -> Style {
        Style::default()
    }
    /// Usage gauge color for a 0-1 fraction: <0.6 ok, <0.85 warn, else crit.
    pub fn usage(&self, frac: f64) -> Style {
        self.level(if frac < 0.6 {
            Level::Ok
        } else if frac < 0.85 {
            Level::Warn
        } else {
            Level::Crit
        })
    }
}
