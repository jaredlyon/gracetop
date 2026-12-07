mod collect;
mod config;
mod model;
#[cfg(test)]
mod replay_tests;
mod sampler;
mod source;
mod ui;

use std::collections::BTreeSet;
use std::error::Error;
use std::io::{self, Write};
use std::path::{Path, PathBuf};
use std::process::ExitCode;
use std::thread;
use std::time::{Duration, Instant};

use clap::{CommandFactory, Parser};
use ratatui::crossterm::event::{self, Event};

use config::{ColorChoice, Config};
use sampler::Sampler;
use source::fixture::{FixtureHost, FixtureMeta, load_meta, step_dir, write_meta};
use source::nvml::{FixtureGpu, NvmlGpu};
use source::real::RealHost;
use source::record::{RecordingGpu, RecordingHost};
use source::{GpuSource, Host};
use ui::{
    Action, App,
    theme::{Theme, ThemeOpts},
};

#[derive(Debug, Parser)]
#[command(
    version,
    about = "Read-only monitor for NVIDIA GB10 / DGX Spark unified memory"
)]
struct Cli {
    /// Refresh interval in milliseconds
    #[arg(short = 'i', long, value_name = "MS", value_parser = clap::value_parser!(u64).range(100..=60_000))]
    interval: Option<u64>,
    /// Read configuration from this file
    #[arg(long, value_name = "PATH")]
    config: Option<PathBuf>,
    /// Print one JSON snapshot after two samples, then exit
    #[arg(long, conflicts_with_all = ["record", "man"])]
    json: bool,
    /// Record a fixture into an empty or new directory
    #[arg(long, value_name = "DIR", conflicts_with_all = ["replay", "man"])]
    record: Option<PathBuf>,
    /// Number of samples to record
    #[arg(long, value_name = "N", default_value_t = 2, requires = "record", value_parser = clap::value_parser!(u32).range(1..))]
    steps: u32,
    /// Preserve sensitive host details in recorded fixtures
    #[arg(long, requires = "record")]
    no_redact: bool,
    /// Replay a recorded fixture instead of reading the host
    #[arg(long, value_name = "DIR", conflicts_with = "man")]
    replay: Option<PathBuf>,
    /// Select a bundled btop theme
    #[arg(long, value_name = "NAME")]
    theme: Option<String>,
    /// List bundled themes, then exit
    #[arg(long)]
    list_themes: bool,
    /// Terminal color depth: auto, truecolor, 256 or 16
    #[arg(long, value_name = "auto|truecolor|256|16")]
    color: Option<ColorChoice>,
    /// Use square boxes, 16-color tty palette and tty graphs
    #[arg(long)]
    tty: bool,
    /// Disable terminal colors (also honors NO_COLOR)
    #[arg(long)]
    no_color: bool,
    /// Write the generated man page to stdout, then exit
    #[arg(long)]
    man: bool,
}

impl Cli {
    fn configure(&self, mut cfg: Config) -> Config {
        if let Some(interval) = self.interval {
            cfg.interval_ms = interval;
        }
        if let Some(theme) = &self.theme {
            cfg.theme.clone_from(theme);
        }
        if let Some(color) = self.color {
            cfg.color = color;
        }
        // One-shot modes take few ticks; re-probe engines on every one so each recorded step has its bodies.
        if self.json || self.record.is_some() {
            cfg.engine_period_ms = cfg.engine_period_ms.min(cfg.interval_ms);
        }
        cfg
    }
}

fn main() -> ExitCode {
    let cli = Cli::parse();
    if cli.list_themes {
        for name in Theme::names() {
            println!("{name}");
        }
        return ExitCode::SUCCESS;
    }
    if cli.man {
        return match clap_mangen::Man::new(Cli::command()).render(&mut io::stdout().lock()) {
            Ok(()) => ExitCode::SUCCESS,
            Err(err) => {
                eprintln!("gracetop: {err}");
                ExitCode::FAILURE
            }
        };
    }
    let cfg = match Config::load(cli.config.as_deref()) {
        Ok(cfg) => cfg,
        Err(err) => {
            eprintln!("gracetop: {err}");
            return ExitCode::from(2);
        }
    };
    match run(&cli, cli.configure(cfg)) {
        Ok(()) => ExitCode::SUCCESS,
        Err(err) => {
            eprintln!("gracetop: {err}");
            if err
                .downcast_ref::<io::Error>()
                .is_some_and(|err| err.kind() == io::ErrorKind::InvalidInput)
            {
                ExitCode::from(2)
            } else {
                ExitCode::FAILURE
            }
        }
    }
}

fn run(cli: &Cli, cfg: Config) -> Result<(), Box<dyn Error>> {
    if let Some(dir) = &cli.record {
        return record(dir, cli.steps, !cli.no_redact, cfg);
    }
    let theme = if cli.json {
        None
    } else {
        Some(
            Theme::load(&ThemeOpts {
                name: cfg.theme.clone(),
                color: cfg.color,
                graph_symbol: cfg.graph_symbol,
                force_tty: cli.tty,
                no_color: cli.no_color,
            })
            .map_err(|err| io::Error::new(io::ErrorKind::InvalidInput, err))?,
        )
    };
    let mut replay = cli.replay.as_deref().map(Replay::open).transpose()?;
    let (host, gpu): (Box<dyn Host>, Box<dyn GpuSource>) = match replay.as_mut() {
        Some(replay) => replay.next_sources()?,
        None => (Box::new(RealHost::new()), Box::new(NvmlGpu::new())),
    };
    let mut sampler = Sampler::new(host, gpu, cfg);
    if let Some(replay) = &replay {
        sampler.set_fixed_dt(Some(replay.meta.dt_ms as f64 / 1000.0));
    }
    if cli.json {
        sampler.tick();
        thread::sleep(Duration::from_millis(sampler.interval_ms()));
        advance_replay(&mut sampler, replay.as_mut())?;
        let snapshot = sampler.tick();
        let mut stdout = io::stdout().lock();
        serde_json::to_writer_pretty(&mut stdout, &snapshot)?;
        writeln!(stdout)?;
        return Ok(());
    }
    // init() installs the terminal-restoring panic hook before enabling raw mode.
    let mut terminal = ratatui::init();
    let result = tui(
        &mut terminal,
        &mut sampler,
        replay.as_mut(),
        theme.expect("TUI startup loads a theme"),
    );
    ratatui::restore();
    result
}

struct Replay {
    dir: PathBuf,
    meta: FixtureMeta,
    next_step: u32,
}

impl Replay {
    fn open(dir: &Path) -> io::Result<Self> {
        let meta = load_meta(dir)?;
        if meta.steps == 0 || !(100..=60_000).contains(&meta.dt_ms) {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "fixture needs at least one step and dt_ms in 100..=60000",
            ));
        }
        Ok(Self {
            dir: dir.to_path_buf(),
            meta,
            next_step: 0,
        })
    }

    fn next_sources(&mut self) -> io::Result<(Box<dyn Host>, Box<dyn GpuSource>)> {
        let dir = step_dir(&self.dir, self.next_step);
        let host = FixtureHost::open(&dir, &self.meta)?;
        let gpu = FixtureGpu::open(&dir);
        self.next_step = if self.next_step == self.meta.steps - 1 {
            0
        } else {
            self.next_step + 1
        };
        Ok((Box::new(host), Box::new(gpu)))
    }
}

fn advance_replay(sampler: &mut Sampler, replay: Option<&mut Replay>) -> io::Result<()> {
    if let Some(replay) = replay {
        let (host, gpu) = replay.next_sources()?;
        sampler.set_sources(host, gpu);
    }
    Ok(())
}

fn record(dir: &Path, steps: u32, redact: bool, cfg: Config) -> Result<(), Box<dyn Error>> {
    prepare_record_dir(dir)?;
    let real = RealHost::new();
    let meta = FixtureMeta {
        steps,
        dt_ms: cfg.interval_ms,
        euid: real.euid(),
        page_size: real.page_size(),
        clock_ticks: real.clock_ticks(),
        redacted: redact,
    };
    let first_dir = step_dir(dir, 0);
    let host = RecordingHost::new(real, &first_dir, redact)?;
    let mut step_notes = host.notes();
    let gpu = RecordingGpu::new(NvmlGpu::new(), &first_dir, redact);
    let mut sampler = Sampler::new(Box::new(host), Box::new(gpu), cfg);
    sampler.set_fixed_dt(Some(meta.dt_ms as f64 / 1000.0));
    let mut notes = BTreeSet::new();
    for step in 0..steps {
        if step > 0 {
            thread::sleep(Duration::from_millis(meta.dt_ms));
            let dir = step_dir(dir, step);
            let host = RecordingHost::new(RealHost::new(), &dir, redact)?;
            step_notes = host.notes();
            let gpu = RecordingGpu::new(NvmlGpu::new(), &dir, redact);
            sampler.set_sources(Box::new(host), Box::new(gpu));
        }
        sampler.tick();
        notes.extend(
            step_notes
                .lock()
                .map_err(|_| io::Error::other("recording notes lock poisoned"))?
                .iter()
                .cloned(),
        );
    }
    write_meta(dir, &meta)?;
    println!("recorded {steps} steps to {}", dir.display());
    if redact {
        println!(
            "redacted: {}",
            notes.into_iter().collect::<Vec<_>>().join(", ")
        );
    } else {
        println!("NOT redacted");
    }
    Ok(())
}

fn prepare_record_dir(dir: &Path) -> io::Result<()> {
    match std::fs::read_dir(dir) {
        Ok(mut entries) => {
            if entries.next().transpose()?.is_some() {
                return Err(io::Error::new(
                    io::ErrorKind::AlreadyExists,
                    format!("{} is not empty", dir.display()),
                ));
            }
            Ok(())
        }
        Err(err) if err.kind() == io::ErrorKind::NotFound => std::fs::create_dir_all(dir),
        Err(err) => Err(err),
    }
}

fn tui(
    terminal: &mut ratatui::DefaultTerminal,
    sampler: &mut Sampler,
    mut replay: Option<&mut Replay>,
    theme: Theme,
) -> Result<(), Box<dyn Error>> {
    let mut app = App::new(theme);
    let mut tick_started = Instant::now();
    let mut snapshot = sampler.tick();
    loop {
        terminal
            .draw(|frame| app.draw(frame, &snapshot, sampler.history(), sampler.interval_ms()))?;
        loop {
            let deadline = tick_started + Duration::from_millis(sampler.interval_ms());
            let now = Instant::now();
            if now >= deadline {
                break;
            }
            if event::poll(deadline.saturating_duration_since(now))? {
                match event::read()? {
                    Event::Key(key) => match app.on_key(key) {
                        Action::Quit => return Ok(()),
                        Action::Faster => sampler.set_interval_ms(sampler.interval_ms() / 2),
                        Action::Slower => sampler.set_interval_ms(sampler.interval_ms() * 2),
                        Action::None => {}
                    },
                    Event::Resize(_, _) => {}
                    _ => continue,
                }
                terminal.draw(|frame| {
                    app.draw(frame, &snapshot, sampler.history(), sampler.interval_ms());
                })?;
            }
        }
        tick_started = Instant::now();
        advance_replay(sampler, replay.as_deref_mut())?;
        snapshot = sampler.tick();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn cli_enforces_interval_and_recording_boundaries() {
        assert!(Cli::try_parse_from(["gracetop", "--interval", "99"]).is_err());
        assert!(Cli::try_parse_from(["gracetop", "--interval", "60001"]).is_err());
        assert!(Cli::try_parse_from(["gracetop", "--steps", "3"]).is_err());
        assert!(Cli::try_parse_from(["gracetop", "--no-redact"]).is_err());
        assert!(Cli::try_parse_from(["gracetop", "--record", "out", "--steps", "0"]).is_err());
        assert!(Cli::try_parse_from(["gracetop", "--record", "out", "--replay", "in"]).is_err());
        assert!(Cli::try_parse_from(["gracetop", "--json", "--replay", "in"]).is_ok());
        let cli = Cli::try_parse_from(["gracetop", "--record", "out"]).unwrap();
        assert_eq!(cli.steps, 2);
    }

    #[test]
    fn theme_and_color_flags_override_config_and_reject_invalid_color_depths() {
        let cli = Cli::try_parse_from([
            "gracetop",
            "--theme",
            "nord",
            "--color",
            "256",
            "--tty",
            "--no-color",
        ])
        .unwrap();
        let cfg = cli.configure(Config {
            theme: "dracula".into(),
            color: ColorChoice::Truecolor,
            ..Config::default()
        });
        assert_eq!(cfg.theme, "nord");
        assert_eq!(cfg.color, ColorChoice::Indexed256);
        assert!(cli.tty);
        assert!(cli.no_color);
        for color in ["auto", "truecolor", "256", "16"] {
            assert!(Cli::try_parse_from(["gracetop", "--color", color]).is_ok());
        }
        assert!(Cli::try_parse_from(["gracetop", "--color", "8"]).is_err());
        assert!(
            Cli::try_parse_from(["gracetop", "--list-themes"])
                .unwrap()
                .list_themes
        );
        let unchanged = Cli::try_parse_from(["gracetop"])
            .unwrap()
            .configure(cfg.clone());
        assert_eq!(unchanged.theme, cfg.theme);
        assert_eq!(unchanged.color, cfg.color);
    }

    #[test]
    fn json_reprobes_engines_at_the_effective_interval_only() {
        for (json, interval, period, expected) in [
            (true, None, 5000, 1000),
            (true, Some(250), 5000, 250),
            (true, Some(1000), 100, 100),
            (false, Some(250), 5000, 5000),
        ] {
            let mut cli = Cli::try_parse_from(["gracetop"]).unwrap();
            cli.json = json;
            cli.interval = interval;
            let cfg = cli.configure(Config {
                interval_ms: 1000,
                engine_period_ms: period,
                ..Config::default()
            });
            assert_eq!(cfg.interval_ms, interval.unwrap_or(1000));
            assert_eq!(cfg.engine_period_ms, expected);
        }
    }

    #[test]
    fn recording_refuses_existing_data() {
        let dir = tempfile::tempdir().unwrap();
        prepare_record_dir(dir.path()).unwrap();
        let file = dir.path().join("keep");
        std::fs::write(&file, "untouched").unwrap();
        assert_eq!(
            prepare_record_dir(dir.path()).unwrap_err().kind(),
            io::ErrorKind::AlreadyExists
        );
        assert_eq!(std::fs::read_to_string(file).unwrap(), "untouched");
    }

    #[test]
    fn replay_cycles_and_serializes_a_versioned_snapshot_without_live_sources() {
        let dir = tempfile::tempdir().unwrap();
        let meta = FixtureMeta {
            steps: 2,
            dt_ms: 1000,
            euid: 1000,
            page_size: 4096,
            clock_ticks: 100,
            redacted: true,
        };
        write_meta(dir.path(), &meta).unwrap();
        for (step, hostname) in [(0, "fixture-first"), (1, "fixture-second")] {
            let root = step_dir(dir.path(), step).join("root/proc/sys/kernel");
            std::fs::create_dir_all(&root).unwrap();
            std::fs::write(root.join("hostname"), hostname).unwrap();
        }
        let mut replay = Replay::open(dir.path()).unwrap();
        let (host, gpu) = replay.next_sources().unwrap();
        let mut sampler = Sampler::new(host, gpu, Config::default());
        sampler.set_fixed_dt(Some(1.0));
        assert_eq!(sampler.tick().header.hostname, "fixture-first");
        advance_replay(&mut sampler, Some(&mut replay)).unwrap();
        let snapshot = sampler.tick();
        let json: serde_json::Value =
            serde_json::from_str(&serde_json::to_string_pretty(&snapshot).unwrap()).unwrap();
        assert_eq!(json["schema_version"], model::SCHEMA_VERSION);
        assert_eq!(json["header"]["hostname"], "fixture-second");
        advance_replay(&mut sampler, Some(&mut replay)).unwrap();
        assert_eq!(sampler.tick().header.hostname, "fixture-first");
    }

    #[test]
    fn replay_rejects_empty_or_invalid_timebase() {
        let dir = tempfile::tempdir().unwrap();
        let mut meta = FixtureMeta {
            steps: 0,
            dt_ms: 1000,
            euid: 1000,
            page_size: 4096,
            clock_ticks: 100,
            redacted: true,
        };
        write_meta(dir.path(), &meta).unwrap();
        assert!(Replay::open(dir.path()).is_err());
        meta.steps = 1;
        meta.dt_ms = 0;
        write_meta(dir.path(), &meta).unwrap();
        assert!(Replay::open(dir.path()).is_err());
    }
}
