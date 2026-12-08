//! btop palettes and gradients (btop, Apache-2.0; see THEMES-NOTICE).
//! Adapted from btop_theme.cpp: Copyright 2021 Aristocratos (jakob@qvantnet.com).
//! gracetop replaces escape sequences with ratatui styles and embeds a curated theme bundle.
//! Colors never replace the ledger glyphs or alert words, and no backgrounds are painted.

use std::collections::{BTreeMap, BTreeSet};

use ratatui::style::{Color, Modifier, Style};
use ratatui::symbols::border;

use crate::config::{ColorChoice, GraphSymbol};
use crate::model::Level;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ColorMode {
    Truecolor,
    Indexed256,
    Ansi16,
    Off,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Grad {
    Cpu,
    Temp,
    Free,
    Cached,
    Available,
    Used,
    Download,
    Upload,
    Process,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BoxKind {
    Mem,
    Gpu,
    Cpu,
    Net,
    Disk,
    Thermal,
    Engines,
    Proc,
}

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
            Seg::Gpu => "GPU alloc",
            Seg::Apps => "anon",
            Seg::Shm => "shm",
            Seg::Kernel => "kernel",
            Seg::Cache => "cache",
            Seg::Unaccounted => "unaccounted",
            Seg::Free => "unused",
        }
    }
}

pub struct ThemeOpts {
    pub name: String,
    pub color: ColorChoice,
    pub graph_symbol: GraphSymbol,
    pub force_tty: bool,
    pub no_color: bool,
}

#[derive(Debug, Clone)]
pub struct Theme {
    pub name: String,
    pub mode: ColorMode,
    pub symbols: GraphSymbol,
    pub tty: bool,
    paint: Paint,
    gradients: [[Color; 101]; 9],
    segments: [Color; 7],
    fade_rgb: [Rgb; 2],
}

#[derive(Debug, Clone)]
struct Paint {
    main: Color,
    title: Color,
    hi: Color,
    inactive: Color,
    graph_text: Color,
    meter_bg: Color,
    div_line: Color,
    // cpu_box, mem_box, net_box, proc_box.
    outlines: [Color; 4],
}

type Rgb = [u8; 3];

const BUNDLED: &[(&str, &str)] = &[
    ("dracula", include_str!("themes/dracula.theme")),
    (
        "everforest-dark-medium",
        include_str!("themes/everforest-dark-medium.theme"),
    ),
    ("flexoki-dark", include_str!("themes/flexoki-dark.theme")),
    ("gruvbox_dark", include_str!("themes/gruvbox_dark.theme")),
    ("kanagawa-wave", include_str!("themes/kanagawa-wave.theme")),
    ("night-owl", include_str!("themes/night-owl.theme")),
    ("nord", include_str!("themes/nord.theme")),
    ("onedark", include_str!("themes/onedark.theme")),
    (
        "solarized_dark",
        include_str!("themes/solarized_dark.theme"),
    ),
    ("tokyo-night", include_str!("themes/tokyo-night.theme")),
];

const GRAD_NAMES: [&str; 9] = [
    "cpu",
    "temp",
    "free",
    "cached",
    "available",
    "used",
    "download",
    "upload",
    "process",
];
const SEG_NAMES: [&str; 7] = [
    "gpu",
    "apps",
    "shm",
    "kernel",
    "cache",
    "unaccounted",
    "free",
];
const DEFAULT_COLORS: &[(&str, Rgb)] = &[
    ("main_fg", [204, 204, 204]),
    ("title", [238, 238, 238]),
    ("hi_fg", [181, 64, 64]),
    ("inactive_fg", [64, 64, 64]),
    ("graph_text", [96, 96, 96]),
    ("meter_bg", [64, 64, 64]),
    ("proc_misc", [13, 231, 86]),
    ("cpu_box", [85, 109, 89]),
    ("mem_box", [108, 108, 75]),
    ("net_box", [92, 88, 141]),
    ("proc_box", [128, 82, 82]),
    ("div_line", [48, 48, 48]),
    ("temp_start", [72, 151, 212]),
    ("temp_mid", [84, 116, 232]),
    ("temp_end", [255, 64, 182]),
    ("cpu_start", [119, 202, 155]),
    ("cpu_mid", [203, 192, 108]),
    ("cpu_end", [220, 76, 76]),
    ("free_start", [56, 79, 33]),
    ("free_mid", [181, 230, 133]),
    ("free_end", [220, 255, 133]),
    ("cached_start", [22, 51, 80]),
    ("cached_mid", [116, 230, 252]),
    ("cached_end", [38, 197, 255]),
    ("available_start", [78, 63, 14]),
    ("available_mid", [255, 215, 122]),
    ("available_end", [255, 184, 20]),
    ("used_start", [89, 43, 38]),
    ("used_mid", [217, 98, 109]),
    ("used_end", [255, 71, 105]),
    ("download_start", [41, 31, 117]),
    ("download_mid", [79, 67, 163]),
    ("download_end", [176, 169, 222]),
    ("upload_start", [98, 6, 101]),
    ("upload_mid", [125, 65, 128]),
    ("upload_end", [220, 175, 222]),
    ("process_start", [128, 208, 163]),
    ("process_mid", [220, 209, 121]),
    ("process_end", [212, 84, 84]),
];

impl Theme {
    pub fn load(o: &ThemeOpts) -> Result<Theme, String> {
        let source = if o.name == "Default" {
            ""
        } else {
            BUNDLED
                .iter()
                .find(|(name, _)| *name == o.name)
                .map(|(_, source)| *source)
                .ok_or_else(|| {
                    format!(
                        "unknown theme {:?}; available: {}",
                        o.name,
                        Self::names().join(", ")
                    )
                })?
        };
        let tty = o.force_tty || on_linux_console();
        let mode = if o.no_color || std::env::var_os("NO_COLOR").is_some() {
            ColorMode::Off
        } else if tty {
            ColorMode::Ansi16
        } else {
            match o.color {
                ColorChoice::Truecolor => ColorMode::Truecolor,
                ColorChoice::Indexed256 => ColorMode::Indexed256,
                ColorChoice::Ansi16 => ColorMode::Ansi16,
                ColorChoice::Auto => match ratatui::crossterm::style::available_color_count() {
                    u16::MAX => ColorMode::Truecolor,
                    256.. => ColorMode::Indexed256,
                    _ => ColorMode::Ansi16,
                },
            }
        };
        Ok(Self::resolved(
            &o.name,
            source,
            mode,
            if tty {
                GraphSymbol::Tty
            } else {
                o.graph_symbol
            },
            tty,
        ))
    }

    pub fn names() -> Vec<&'static str> {
        let mut names: Vec<_> = BUNDLED.iter().map(|(name, _)| *name).collect();
        names.sort_unstable();
        names.insert(0, "Default");
        names
    }

    #[cfg(test)]
    pub fn default_truecolor() -> Theme {
        Self::resolved(
            "Default",
            "",
            ColorMode::Truecolor,
            GraphSymbol::Braille,
            false,
        )
    }

    #[cfg(test)]
    pub fn off() -> Theme {
        Self::resolved("Default", "", ColorMode::Off, GraphSymbol::Braille, false)
    }

    fn resolved(
        name: &str,
        source: &str,
        mode: ColorMode,
        symbols: GraphSymbol,
        tty: bool,
    ) -> Theme {
        let palette = parse_palette(source);
        let rgb = |key: &str| palette[key].expect("required palette color");
        let color = |key: &str| convert(rgb(key), mode);
        let mut paint = Paint {
            main: color("main_fg"),
            title: color("title"),
            hi: color("hi_fg"),
            inactive: color("inactive_fg"),
            graph_text: color("graph_text"),
            meter_bg: color("meter_bg"),
            div_line: color("div_line"),
            outlines: [
                color("cpu_box"),
                color("mem_box"),
                color("net_box"),
                color("proc_box"),
            ],
        };
        let mut gradients = std::array::from_fn(|i| {
            let base = GRAD_NAMES[i];
            gradient(
                rgb(&format!("{base}_start")),
                palette[&format!("{base}_mid")],
                palette[&format!("{base}_end")],
            )
            .map(|rgb| convert(rgb, mode))
        });
        let mut fade_rgb = [rgb("main_fg"), rgb("inactive_fg")];
        if mode == ColorMode::Ansi16 {
            paint = Paint {
                main: Color::Gray,
                title: Color::White,
                hi: Color::LightRed,
                inactive: Color::DarkGray,
                graph_text: Color::DarkGray,
                meter_bg: Color::DarkGray,
                div_line: Color::DarkGray,
                outlines: [Color::Green, Color::Yellow, Color::Magenta, Color::Red],
            };
            let stops = [
                (Color::LightGreen, Some(Color::LightYellow), Color::LightRed),
                (
                    Color::LightBlue,
                    Some(Color::LightCyan),
                    Color::LightMagenta,
                ),
                (Color::Green, None, Color::LightGreen),
                (Color::Cyan, None, Color::LightCyan),
                (Color::Yellow, None, Color::LightYellow),
                (Color::Red, None, Color::LightRed),
                (Color::Blue, None, Color::LightBlue),
                (Color::Magenta, None, Color::LightMagenta),
                (Color::Green, Some(Color::Yellow), Color::Red),
            ];
            gradients = stops.map(|(start, mid, end)| {
                std::array::from_fn(|i| match mid {
                    Some(mid) if i > 33 && i <= 66 => mid,
                    Some(_) if i > 66 => end,
                    None if i > 50 => end,
                    _ => start,
                })
            });
            fade_rgb = [[192, 192, 192], [128, 128, 128]];
        }
        let fallback = [
            if mode == ColorMode::Ansi16 {
                Color::LightGreen
            } else {
                color("proc_misc")
            },
            gradients[Grad::Available as usize][100],
            gradients[Grad::Upload as usize][100],
            gradients[Grad::Download as usize][100],
            gradients[Grad::Cached as usize][100],
            paint.graph_text,
            paint.meter_bg,
        ];
        let segments = std::array::from_fn(|i| {
            if mode == ColorMode::Ansi16 {
                return fallback[i];
            }
            palette
                .get(SEG_NAMES[i])
                .copied()
                .flatten()
                .map(|rgb| convert(rgb, mode))
                .unwrap_or(fallback[i])
        });
        Theme {
            name: name.into(),
            mode,
            symbols,
            tty,
            paint,
            gradients,
            segments,
            fade_rgb,
        }
    }

    fn style(&self, color: Color) -> Style {
        if self.mode == ColorMode::Off {
            Style::default()
        } else {
            Style::default().fg(color)
        }
    }

    pub fn main(&self) -> Style {
        self.style(self.paint.main)
    }
    pub fn title(&self) -> Style {
        self.style(self.paint.title).add_modifier(Modifier::BOLD)
    }
    pub fn hi(&self) -> Style {
        self.style(self.paint.hi).add_modifier(Modifier::BOLD)
    }
    pub fn inactive(&self) -> Style {
        self.style(self.paint.inactive)
    }
    pub fn graph_text(&self) -> Style {
        self.style(self.paint.graph_text)
    }
    pub fn div_line(&self) -> Style {
        self.style(self.paint.div_line)
    }
    pub fn meter_bg(&self) -> Style {
        self.style(self.paint.meter_bg)
    }

    pub fn outline(&self, b: BoxKind, level: Level) -> Style {
        if level != Level::Ok {
            return self.level(level);
        }
        self.style(
            self.paint.outlines[match b {
                BoxKind::Gpu | BoxKind::Cpu => 0,
                BoxKind::Mem | BoxKind::Disk => 1,
                BoxKind::Net | BoxKind::Thermal => 2,
                BoxKind::Engines | BoxKind::Proc => 3,
            }],
        )
    }

    pub fn grad(&self, g: Grad, pct: f64) -> Style {
        self.style(self.gradients[g as usize][pct.clamp(0.0, 100.0).round() as usize])
    }

    pub fn seg(&self, s: Seg) -> Style {
        self.style(self.segments[s as usize])
    }

    pub fn level(&self, l: Level) -> Style {
        match l {
            Level::Ok => self.main(),
            Level::Warn => self.grad(Grad::Cpu, 50.0).add_modifier(Modifier::BOLD),
            Level::Crit => self.grad(Grad::Cpu, 100.0).add_modifier(Modifier::BOLD),
        }
    }

    pub fn level_tag(l: Level) -> &'static str {
        match l {
            Level::Ok => "",
            Level::Warn => "⚠ warn",
            Level::Crit => "✖ crit",
        }
    }

    pub fn fade(&self, frac: f64) -> Style {
        self.style(convert(
            blend(self.fade_rgb[0], self.fade_rgb[1], frac.clamp(0.0, 1.0)),
            self.mode,
        ))
    }

    pub fn border_set(&self) -> border::Set<'static> {
        if self.tty {
            border::PLAIN
        } else {
            border::ROUNDED
        }
    }
}

pub fn on_linux_console() -> bool {
    // ttyname's shared C buffer is avoided; procfs resolves the same stdin device on Linux.
    std::fs::read_link("/proc/self/fd/0")
        .is_ok_and(|path| path.as_os_str().as_encoded_bytes().starts_with(b"/dev/tty"))
}

fn parse_rgb(value: &str) -> Option<Rgb> {
    if let Some(hex) = value.strip_prefix('#') {
        if !hex.is_ascii() {
            return None;
        }
        return match hex.len() {
            2 => u8::from_str_radix(hex, 16).ok().map(|v| [v; 3]),
            6 => Some([
                u8::from_str_radix(&hex[0..2], 16).ok()?,
                u8::from_str_radix(&hex[2..4], 16).ok()?,
                u8::from_str_radix(&hex[4..6], 16).ok()?,
            ]),
            _ => None,
        };
    }
    let mut channels = value.split_whitespace();
    let rgb = [
        channels.next()?.parse().ok()?,
        channels.next()?.parse().ok()?,
        channels.next()?.parse().ok()?,
    ];
    channels.next().is_none().then_some(rgb)
}

fn parse_palette(source: &str) -> BTreeMap<String, Option<Rgb>> {
    let mut palette: BTreeMap<_, _> = DEFAULT_COLORS
        .iter()
        .map(|&(key, rgb)| (key.to_owned(), Some(rgb)))
        .collect();
    let mut supplied = BTreeSet::new();
    for line in source.lines().map(str::trim) {
        let Some((key, value)) = line
            .strip_prefix("theme[")
            .and_then(|line| line.split_once(']'))
        else {
            continue;
        };
        if !palette.contains_key(key) && !SEG_NAMES.contains(&key) {
            continue;
        }
        let Some(value) = value.trim().strip_prefix('=').map(str::trim) else {
            continue;
        };
        let value = if let Some(quoted) = value.strip_prefix('"') {
            let Some((value, _)) = quoted.split_once('"') else {
                continue;
            };
            value
        } else {
            value
        };
        if value.is_empty() && (key.ends_with("_mid") || key.ends_with("_end")) {
            palette.insert(key.to_owned(), None);
            supplied.insert(key);
        } else if let Some(rgb) = parse_rgb(value) {
            palette.insert(key.to_owned(), Some(rgb));
            supplied.insert(key);
        }
    }
    if !source.is_empty() {
        for (key, fallback) in [
            ("graph_text", "inactive_fg"),
            ("meter_bg", "inactive_fg"),
            ("process_start", "cpu_start"),
            ("process_mid", "cpu_mid"),
            ("process_end", "cpu_end"),
        ] {
            if !supplied.contains(key) {
                palette.insert(key.to_owned(), palette[fallback]);
            }
        }
    }
    palette
}

fn gradient(start: Rgb, mid: Option<Rgb>, end: Option<Rgb>) -> [Rgb; 101] {
    std::array::from_fn(|i| match (mid, end) {
        (_, None) => start,
        (None, Some(end)) => interpolate(start, end, i, 100),
        (Some(mid), Some(_)) if i <= 50 => interpolate(start, mid, i, 50),
        (Some(mid), Some(end)) => interpolate(mid, end, i - 50, 50),
    })
}

fn interpolate(start: Rgb, end: Rgb, step: usize, range: usize) -> Rgb {
    // Match btop's integer division (including truncation toward zero on falling channels).
    std::array::from_fn(|i| {
        (start[i] as i32 + step as i32 * (end[i] as i32 - start[i] as i32) / range as i32) as u8
    })
}

fn blend(start: Rgb, end: Rgb, frac: f64) -> Rgb {
    std::array::from_fn(|i| {
        (start[i] as f64 + (end[i] as f64 - start[i] as f64) * frac).round() as u8
    })
}

fn indexed([r, g, b]: Rgb) -> u8 {
    let gray = (r as f64 / 11.0).round() as u8;
    if gray == (g as f64 / 11.0).round() as u8 && gray == (b as f64 / 11.0).round() as u8 {
        232 + gray.min(23)
    } else {
        16 + (r as f64 / 51.0).round() as u8 * 36
            + (g as f64 / 51.0).round() as u8 * 6
            + (b as f64 / 51.0).round() as u8
    }
}

fn convert(rgb: Rgb, mode: ColorMode) -> Color {
    match mode {
        ColorMode::Truecolor => Color::Rgb(rgb[0], rgb[1], rgb[2]),
        ColorMode::Indexed256 => Color::Indexed(indexed(rgb)),
        // Only row fading converts RGB in ANSI mode; all other colors use btop's TTY table.
        ColorMode::Ansi16 => {
            if rgb[0] >= 160 {
                Color::Gray
            } else {
                Color::DarkGray
            }
        }
        ColorMode::Off => Color::Reset,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn color_syntax_and_palette_fallbacks() {
        assert_eq!(parse_rgb("#cc"), Some([204; 3]));
        assert_eq!(parse_rgb("#b54040"), Some([181, 64, 64]));
        assert_eq!(parse_rgb("13 231 86"), Some([13, 231, 86]));
        for value in ["#", "#12345", "#éabcd", "256 0 0", "1 2", "1 2 3 4"] {
            assert_eq!(parse_rgb(value), None);
        }
        let p = parse_palette(
            "# comment\ntheme[main_fg]=\"#cc\"\ntheme[unknown]=\"#ff\"\ntheme[cpu_mid]=\"\"\ntheme[gpu]=\"1 2 3\"",
        );
        assert_eq!(p["main_fg"], Some([204; 3]));
        assert_eq!(p["title"], Some([238; 3]));
        assert_eq!(p["gpu"], Some([1, 2, 3]));
        assert_eq!(p["cpu_mid"], None);
        assert!(!p.contains_key("unknown"));
    }

    #[test]
    fn nord_optional_colors_follow_its_palette_in_both_color_modes() {
        let source = BUNDLED.iter().find(|(name, _)| *name == "nord").unwrap().1;
        for mode in [ColorMode::Truecolor, ColorMode::Indexed256] {
            let t = Theme::resolved("nord", source, mode, GraphSymbol::Braille, false);
            assert_eq!(t.paint.graph_text, t.paint.inactive);
            assert_eq!(t.paint.meter_bg, t.paint.inactive);
            for pct in 0..=100 {
                assert_eq!(
                    t.grad(Grad::Process, f64::from(pct)),
                    t.grad(Grad::Cpu, f64::from(pct))
                );
            }
        }
    }

    #[test]
    fn residual_fallback_uses_neutral_graph_text_in_every_color_mode() {
        for mode in [
            ColorMode::Truecolor,
            ColorMode::Indexed256,
            ColorMode::Ansi16,
            ColorMode::Off,
        ] {
            for (name, source) in std::iter::once(&("Default", "")).chain(BUNDLED.iter()) {
                let t = Theme::resolved(name, source, mode, GraphSymbol::Braille, false);
                assert_eq!(t.seg(Seg::Unaccounted), t.graph_text(), "{name} {mode:?}");
            }
        }
    }

    #[test]
    fn explicit_optional_colors_and_default_palette_are_preserved() {
        let p = parse_palette(
            "theme[inactive_fg]=\"#11\"\ntheme[graph_text]=\"#22\"\ntheme[meter_bg]=\"#33\"\ntheme[cpu_start]=\"#44\"\ntheme[cpu_mid]=\"\"\ntheme[cpu_end]=\"#55\"\ntheme[process_start]=\"#66\"\ntheme[process_mid]=\"\"\ntheme[process_end]=\"#77\"",
        );
        assert_eq!(p["graph_text"], Some([34; 3]));
        assert_eq!(p["meter_bg"], Some([51; 3]));
        assert_eq!(p["process_start"], Some([102; 3]));
        assert_eq!(p["process_mid"], None);
        assert_eq!(p["process_end"], Some([119; 3]));
        let default = parse_palette("");
        assert_eq!(default["graph_text"], Some([96; 3]));
        assert_eq!(default["process_end"], Some([212, 84, 84]));
        let inherited = parse_palette("theme[cpu_mid]=\"\"");
        assert_eq!(inherited["process_mid"], None);
    }

    #[test]
    fn gradient_endpoints_midpoint_and_flat() {
        let g = gradient([0, 100, 200], Some([50, 50, 50]), Some([100, 0, 100]));
        assert_eq!(g[0], [0, 100, 200]);
        assert_eq!(g[50], [50, 50, 50]);
        assert_eq!(g[100], [100, 0, 100]);
        assert_eq!(g[25], [25, 75, 125]);
        assert_eq!(gradient([10; 3], None, Some([110; 3]))[50], [60; 3]);
        assert_eq!(gradient([17; 3], None, None), [[17; 3]; 101]);
        let t = Theme::default_truecolor();
        assert_eq!(t.grad(Grad::Cpu, -1.0).fg, Some(Color::Rgb(119, 202, 155)));
        assert_eq!(t.grad(Grad::Cpu, 50.0).fg, Some(Color::Rgb(203, 192, 108)));
        assert_eq!(t.grad(Grad::Cpu, 101.0).fg, Some(Color::Rgb(220, 76, 76)));
    }

    #[test]
    fn btop_256_conversion() {
        assert_eq!(indexed([181, 64, 64]), 167);
        assert_eq!(indexed([204; 3]), 251);
        assert_eq!(indexed([255; 3]), 255);
    }

    #[test]
    fn every_bundled_theme_loads_and_unknown_lists_names() {
        for name in Theme::names() {
            let t = Theme::load(&ThemeOpts {
                name: name.into(),
                color: ColorChoice::Truecolor,
                graph_symbol: GraphSymbol::Braille,
                force_tty: false,
                no_color: false,
            })
            .unwrap();
            assert_eq!(t.name, name);
        }
        let opts = ThemeOpts {
            name: "missing".into(),
            color: ColorChoice::Auto,
            graph_symbol: GraphSymbol::Braille,
            force_tty: false,
            no_color: false,
        };
        assert_eq!(
            Theme::load(&opts).unwrap_err(),
            format!(
                "unknown theme \"missing\"; available: {}",
                Theme::names().join(", ")
            )
        );
        assert_eq!(Theme::names()[0], "Default");
        assert!(Theme::names()[1..].windows(2).all(|pair| pair[0] < pair[1]));
    }

    #[test]
    fn off_styles_keep_only_modifiers() {
        let t = Theme::off();
        assert_eq!(t.grad(Grad::Cpu, 50.0), Style::default());
        for s in Seg::ALL {
            assert_eq!(t.seg(s), Style::default());
        }
        assert_eq!(t.outline(BoxKind::Mem, Level::Ok), Style::default());
        assert_eq!(
            t.outline(BoxKind::Mem, Level::Warn),
            Style::default().add_modifier(Modifier::BOLD)
        );
        assert_eq!(t.fade(0.5), Style::default());
        assert_eq!(t.title(), Style::default().add_modifier(Modifier::BOLD));
    }

    #[test]
    fn tty_forces_symbols_square_border_and_ansi_palette() {
        // Resolve directly so this test is independent of the runner's NO_COLOR environment.
        let t = Theme::resolved(
            "nord",
            BUNDLED.iter().find(|(name, _)| *name == "nord").unwrap().1,
            ColorMode::Ansi16,
            GraphSymbol::Tty,
            true,
        );
        assert_eq!(t.mode, ColorMode::Ansi16);
        assert_eq!(t.symbols, GraphSymbol::Tty);
        assert_eq!(t.border_set(), border::PLAIN);
        assert_eq!(t.outline(BoxKind::Cpu, Level::Ok).fg, Some(Color::Green));
        assert_eq!(t.grad(Grad::Cpu, 33.0).fg, Some(Color::LightGreen));
        assert_eq!(t.grad(Grad::Cpu, 34.0).fg, Some(Color::LightYellow));
        assert_eq!(t.grad(Grad::Cpu, 67.0).fg, Some(Color::LightRed));
        assert_eq!(t.grad(Grad::Free, 50.0).fg, Some(Color::Green));
        assert_eq!(t.grad(Grad::Free, 51.0).fg, Some(Color::LightGreen));
        let opts = ThemeOpts {
            name: "nord".into(),
            color: ColorChoice::Truecolor,
            graph_symbol: GraphSymbol::Block,
            force_tty: true,
            no_color: false,
        };
        let forced = Theme::load(&opts).unwrap();
        assert!(forced.tty);
        assert_eq!(forced.symbols, GraphSymbol::Tty);
        assert_eq!(
            forced.mode,
            if std::env::var_os("NO_COLOR").is_some() {
                ColorMode::Off
            } else {
                ColorMode::Ansi16
            }
        );
    }

    #[test]
    fn segment_overrides_and_row_fade() {
        let t = Theme::resolved(
            "custom",
            "theme[gpu]=\"#123456\"",
            ColorMode::Truecolor,
            GraphSymbol::Braille,
            false,
        );
        assert_eq!(t.seg(Seg::Gpu).fg, Some(Color::Rgb(18, 52, 86)));
        assert_eq!(t.seg(Seg::Apps), t.grad(Grad::Available, 100.0));
        assert_eq!(t.fade(0.0), t.main());
        assert_eq!(t.fade(1.0), t.inactive());
        assert_eq!(t.fade(0.5).fg, Some(Color::Rgb(134, 134, 134)));
        assert_eq!(Seg::ALL.map(Seg::fill), ['█', '▓', '▞', '▒', '░', '?', '·']);
    }
}
