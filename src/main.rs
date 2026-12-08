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
use std::os::unix::fs::{DirBuilderExt, MetadataExt};
use std::path::{Path, PathBuf};
use std::process::ExitCode;
use std::sync::atomic::{AtomicI32, Ordering};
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
    /// Refresh interval in milliseconds (100-60000, inclusive)
    #[arg(short = 'i', long, value_name = "MS", value_parser = clap::value_parser!(u64).range(100..=60_000))]
    interval: Option<u64>,
    /// Read configuration from this file
    #[arg(long, value_name = "PATH")]
    config: Option<PathBuf>,
    /// Print one JSON snapshot after two samples, then exit; conflicts with --record and --man
    #[arg(long, conflicts_with_all = ["record", "man"])]
    json: bool,
    /// Record a fixture into an empty or new directory; conflicts with --json, --replay and --man
    #[arg(long, value_name = "DIR", conflicts_with_all = ["replay", "man"])]
    record: Option<PathBuf>,
    /// Number of samples to record (at least 1); requires --record
    #[arg(long, value_name = "N", default_value_t = 2, requires = "record", value_parser = clap::value_parser!(u32).range(1..))]
    steps: u32,
    /// Preserve sensitive host details in recorded fixtures; requires --record
    #[arg(long, requires = "record")]
    no_redact: bool,
    /// Replay a recorded fixture instead of reading the host; conflicts with --record and --man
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
    /// Show process CPU usage per core instead of as a share of all CPUs
    #[arg(long)]
    proc_per_core: bool,
    /// Write the generated man page to stdout, then exit; conflicts with --json, --record and --replay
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
        cfg.proc_per_core |= self.proc_per_core;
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
        Ok(code) => code,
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

fn run(cli: &Cli, mut cfg: Config) -> Result<ExitCode, Box<dyn Error>> {
    if let Some(dir) = &cli.record {
        return record(dir, cli.steps, !cli.no_redact, cfg).map(|()| ExitCode::SUCCESS);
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
    if cli.json
        && let Some(replay) = &replay
    {
        replay.configure(&mut cfg);
    }
    let proc_per_core = cfg.proc_per_core;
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
        return Ok(ExitCode::SUCCESS);
    }
    // init() installs the terminal-restoring panic hook before enabling raw mode.
    let mut terminal = ratatui::init();
    let result = (|| {
        install_tui_signal_handlers()?;
        tui(
            &mut terminal,
            &mut sampler,
            replay.as_mut(),
            theme.expect("TUI startup loads a theme"),
            proc_per_core,
        )
    })();
    ratatui::restore();
    // A signal can also interrupt terminal IO, so prefer it over an interrupted-call error.
    match tui_signal_exit_code() {
        Some(code) => Ok(code),
        None => result,
    }
}

struct Replay {
    dir: PathBuf,
    meta: FixtureMeta,
    next_step: u32,
}

impl Replay {
    fn open(dir: &Path) -> io::Result<Self> {
        let meta = load_meta(dir)?;
        if !meta.step_dt_ms.is_empty()
            && (meta.step_dt_ms.len() != meta.steps as usize
                || meta.step_dt_ms[0] != 0
                || meta.step_dt_ms.iter().skip(1).any(|dt| *dt == 0))
        {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "invalid per-step timebase",
            ));
        }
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

    fn dt_ms(&self) -> u64 {
        self.meta
            .step_dt_ms
            .get(self.next_step as usize)
            .copied()
            .filter(|dt| *dt > 0)
            .unwrap_or(self.meta.dt_ms)
    }

    fn configure(&self, cfg: &mut Config) {
        let dt = self
            .meta
            .step_dt_ms
            .iter()
            .skip(1)
            .copied()
            .min()
            .unwrap_or(self.meta.dt_ms);
        cfg.engine_period_ms = cfg.engine_period_ms.min(dt);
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
        let wrapped = replay.next_step == 0;
        let dt_ms = replay.dt_ms();
        let (host, gpu) = replay.next_sources()?;
        if wrapped {
            sampler.reset_sources(host, gpu);
        } else {
            sampler.set_sources(host, gpu);
        }
        sampler.set_fixed_dt(Some(dt_ms as f64 / 1000.0));
    }
    Ok(())
}

fn record(dir: &Path, steps: u32, redact: bool, cfg: Config) -> Result<(), Box<dyn Error>> {
    prepare_record_dir(dir)?;
    let real = RealHost::new();
    let mut meta = FixtureMeta {
        steps,
        dt_ms: cfg.interval_ms,
        euid: real.euid(),
        page_size: real.page_size(),
        clock_ticks: real.clock_ticks(),
        redacted: redact,
        step_dt_ms: Vec::new(),
    };
    let first_dir = step_dir(dir, 0);
    let host = RecordingHost::new(real, &first_dir, redact)?;
    let mut step_notes = host.notes();
    let gpu = RecordingGpu::new(NvmlGpu::new(), &first_dir, redact);
    let mut sampler = Sampler::new(Box::new(host), Box::new(gpu), cfg);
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
        meta.step_dt_ms.push(
            sampler
                .record_tick()
                .map_err(|err| io::Error::other(format!("recording failed: {err}")))?,
        );
        notes.extend(
            step_notes
                .lock()
                .map_err(|_| io::Error::other("recording notes lock poisoned"))?
                .iter()
                .cloned(),
        );
    }
    write_meta(dir, &meta).map_err(|err| io::Error::other(format!("recording failed: {err}")))?;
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

fn record_dir_metadata_is_safe(uid: u32, gid: u32, mode: u32, euid: u32, egid: u32) -> bool {
    uid == euid && mode & 0o002 == 0 && (mode & 0o020 == 0 || gid == egid)
}

fn prepare_record_dir(dir: &Path) -> io::Result<()> {
    match std::fs::symlink_metadata(dir) {
        Ok(meta) => {
            if !meta.is_dir()
                || !record_dir_metadata_is_safe(
                    meta.uid(),
                    meta.gid(),
                    meta.mode(),
                    unsafe { libc::geteuid() },
                    unsafe { libc::getegid() },
                )
            {
                return Err(io::Error::new(
                    io::ErrorKind::PermissionDenied,
                    "record directory must be owned by you and not writable by other users",
                ));
            }
            if std::fs::read_dir(dir)?.next().transpose()?.is_some() {
                return Err(io::Error::new(
                    io::ErrorKind::AlreadyExists,
                    format!("{} is not empty", dir.display()),
                ));
            }
            Ok(())
        }
        Err(err) if err.kind() == io::ErrorKind::NotFound => std::fs::DirBuilder::new()
            .recursive(true)
            .mode(0o700)
            .create(dir),
        Err(err) => Err(err),
    }
}

static TUI_SIGNAL: AtomicI32 = AtomicI32::new(0);

extern "C" fn handle_tui_signal(signal: libc::c_int) {
    TUI_SIGNAL.store(signal, Ordering::Relaxed);
}

fn install_tui_signal_handlers() -> io::Result<()> {
    // SAFETY: sigaction is a C struct; its mask is initialized before registration.
    let mut action: libc::sigaction = unsafe { std::mem::zeroed() };
    action.sa_sigaction = handle_tui_signal as *const () as libc::sighandler_t;
    // A repeated signal must still terminate if terminal IO blocks graceful cleanup.
    action.sa_flags = libc::SA_RESETHAND;
    // SAFETY: action owns a valid mask, and the handler only performs a lock-free atomic store.
    unsafe {
        libc::sigemptyset(&mut action.sa_mask);
        for signal in [libc::SIGTERM, libc::SIGINT] {
            if libc::sigaction(signal, &action, std::ptr::null_mut()) == -1 {
                return Err(io::Error::last_os_error());
            }
        }
    }
    Ok(())
}

fn tui_signal_exit_code() -> Option<ExitCode> {
    match TUI_SIGNAL.load(Ordering::Relaxed) {
        0 => None,
        signal => Some(ExitCode::from((128 + signal) as u8)),
    }
}

fn tui(
    terminal: &mut ratatui::DefaultTerminal,
    sampler: &mut Sampler,
    mut replay: Option<&mut Replay>,
    theme: Theme,
    proc_per_core: bool,
) -> Result<ExitCode, Box<dyn Error>> {
    let mut app = App::new(theme, proc_per_core);
    let mut tick_started = Instant::now();
    let mut snapshot = sampler.tick();
    loop {
        if let Some(code) = tui_signal_exit_code() {
            return Ok(code);
        }
        terminal
            .draw(|frame| app.draw(frame, &snapshot, sampler.history(), sampler.interval_ms()))?;
        loop {
            if let Some(code) = tui_signal_exit_code() {
                return Ok(code);
            }
            let deadline = tick_started + Duration::from_millis(sampler.interval_ms());
            let now = Instant::now();
            if now >= deadline {
                break;
            }
            let poll_slice = deadline
                .saturating_duration_since(now)
                .min(Duration::from_millis(100));
            if event::poll(poll_slice)? {
                match event::read()? {
                    Event::Key(key) => match app.on_key(key) {
                        Action::Quit => return Ok(ExitCode::SUCCESS),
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
    fn tui_signals_return_conventional_exit_codes_without_a_terminal() {
        assert_eq!(tui_signal_exit_code(), None);
        for (signal, expected) in [(libc::SIGTERM, 143), (libc::SIGINT, 130)] {
            handle_tui_signal(signal);
            assert_eq!(tui_signal_exit_code(), Some(ExitCode::from(expected)));
        }
        TUI_SIGNAL.store(0, Ordering::Relaxed);
        assert_eq!(tui_signal_exit_code(), None);
    }

    #[test]
    fn tui_signal_handlers_preserve_hangup_and_allow_forced_exit() {
        const CHILD_ENV: &str = "GRACETOP_TEST_SIGNAL_HANDLERS";
        if std::env::var_os(CHILD_ENV).is_none() {
            // Signal dispositions are process-wide; isolate this test from parallel tests.
            let output = std::process::Command::new(std::env::current_exe().unwrap())
                .args([
                    "--exact",
                    "tests::tui_signal_handlers_preserve_hangup_and_allow_forced_exit",
                    "--nocapture",
                ])
                .env(CHILD_ENV, "1")
                .output()
                .unwrap();
            assert!(
                output.status.success(),
                "{}\n{}",
                String::from_utf8_lossy(&output.stdout),
                String::from_utf8_lossy(&output.stderr),
            );
            return;
        }

        // SAFETY: this isolated child installs a valid default disposition for SIGHUP.
        assert_ne!(
            unsafe { libc::signal(libc::SIGHUP, libc::SIG_DFL) },
            libc::SIG_ERR
        );
        install_tui_signal_handlers().unwrap();
        for signal in [libc::SIGHUP, libc::SIGTERM, libc::SIGINT] {
            // SAFETY: sigaction initializes this valid output struct without changing the handler.
            let mut action: libc::sigaction = unsafe { std::mem::zeroed() };
            assert_eq!(
                unsafe { libc::sigaction(signal, std::ptr::null(), &mut action) },
                0
            );
            if signal == libc::SIGHUP {
                assert_eq!(action.sa_sigaction, libc::SIG_DFL);
            } else {
                assert_eq!(
                    action.sa_sigaction,
                    handle_tui_signal as *const () as libc::sighandler_t
                );
                assert_ne!(action.sa_flags & libc::SA_RESETHAND, 0);
            }
        }
    }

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
        use std::os::unix::fs::PermissionsExt;
        let dir = tempfile::tempdir().unwrap();
        std::fs::set_permissions(dir.path(), std::fs::Permissions::from_mode(0o775)).unwrap();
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
            step_dt_ms: Vec::new(),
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
            step_dt_ms: Vec::new(),
        };
        write_meta(dir.path(), &meta).unwrap();
        assert!(Replay::open(dir.path()).is_err());
        meta.steps = 1;
        meta.dt_ms = 0;
        write_meta(dir.path(), &meta).unwrap();
        assert!(Replay::open(dir.path()).is_err());
    }

    #[test]
    fn process_cpu_flag_preserves_config_and_overrides_default() {
        let default = Cli::try_parse_from(["gracetop"]).unwrap();
        assert!(!default.configure(Config::default()).proc_per_core);
        assert!(
            default
                .configure(Config {
                    proc_per_core: true,
                    ..Config::default()
                })
                .proc_per_core
        );
        let cli = Cli::try_parse_from(["gracetop", "--proc-per-core"]).unwrap();
        assert!(cli.configure(Config::default()).proc_per_core);
    }

    #[test]
    fn recording_requires_a_private_owned_directory() {
        use std::os::unix::fs::{PermissionsExt, symlink};
        let dir = tempfile::tempdir().unwrap();
        let fresh = dir.path().join("fresh");
        prepare_record_dir(&fresh).unwrap();
        assert_eq!(std::fs::metadata(&fresh).unwrap().mode() & 0o777, 0o700);
        std::fs::set_permissions(&fresh, std::fs::Permissions::from_mode(0o777)).unwrap();
        assert_eq!(
            prepare_record_dir(&fresh).unwrap_err().kind(),
            io::ErrorKind::PermissionDenied
        );
        symlink(dir.path(), dir.path().join("link")).unwrap();
        assert!(prepare_record_dir(&dir.path().join("link")).is_err());
    }

    #[test]
    fn recording_directory_permissions_distinguish_own_and_foreign_groups() {
        for (uid, gid, mode, expected) in [
            (1000, 1000, 0o775, true),
            (1000, 1000, 0o770, true),
            (1000, 1000, 0o777, false),
            (1000, 2000, 0o770, false),
            (1000, 2000, 0o755, true),
            (2000, 1000, 0o700, false),
        ] {
            assert_eq!(
                record_dir_metadata_is_safe(uid, gid, mode, 1000, 1000),
                expected,
                "uid={uid}, gid={gid}, mode={mode:o}",
            );
        }
    }

    fn counter_fixture(dir: &Path) {
        let meta = FixtureMeta {
            steps: 2,
            dt_ms: 1000,
            euid: 1000,
            page_size: 4096,
            clock_ticks: 100,
            redacted: true,
            step_dt_ms: vec![0, 1570],
        };
        write_meta(dir, &meta).unwrap();
        for (step, tokens, swaps) in [(0, 0, 100), (1, 1570, 104)] {
            let step = step_dir(dir, step);
            std::fs::create_dir_all(step.join("root/proc")).unwrap();
            std::fs::create_dir_all(step.join("http/8000")).unwrap();
            std::fs::write(
                step.join("root/proc/vmstat"),
                format!("pswpin {swaps}\npswpout 0\npgmajfault 0\noom_kill 0\n"),
            )
            .unwrap();
            std::fs::write(
                step.join("http/8000/metrics"),
                format!("vllm:num_requests_running 1\nvllm:generation_tokens_total {tokens}\n"),
            )
            .unwrap();
        }
    }

    #[test]
    fn replay_uses_measured_intervals_and_resets_collectors_on_wrap() {
        let dir = tempfile::tempdir().unwrap();
        counter_fixture(dir.path());
        let mut replay = Replay::open(dir.path()).unwrap();
        let mut cfg = Config::default();
        replay.configure(&mut cfg);
        let (host, gpu) = replay.next_sources().unwrap();
        let mut sampler = Sampler::new(host, gpu, cfg);
        sampler.tick();
        advance_replay(&mut sampler, Some(&mut replay)).unwrap();
        let second = sampler.tick();
        assert!(
            (second.memory.pressure.swap_in_bytes_per_s.get().unwrap() - 16384.0 / 1.57).abs()
                < 0.001
        );
        advance_replay(&mut sampler, Some(&mut replay)).unwrap();
        let first = sampler.tick();
        assert_eq!(
            first.memory.pressure.swap_in_bytes_per_s,
            model::Val::na("warming up")
        );
        advance_replay(&mut sampler, Some(&mut replay)).unwrap();
        assert_eq!(
            sampler.tick().memory.pressure.swap_in_bytes_per_s,
            second.memory.pressure.swap_in_bytes_per_s
        );
    }

    #[test]
    fn json_replay_engine_rates_ignore_playback_interval() {
        let dir = tempfile::tempdir().unwrap();
        counter_fixture(dir.path());
        for interval in [100, 1000, 5000] {
            let cli =
                Cli::try_parse_from(["gracetop", "--json", "--interval", &interval.to_string()])
                    .unwrap();
            let mut cfg = cli.configure(Config::default());
            let mut replay = Replay::open(dir.path()).unwrap();
            replay.configure(&mut cfg);
            let (host, gpu) = replay.next_sources().unwrap();
            let mut sampler = Sampler::new(host, gpu, cfg);
            sampler.tick();
            advance_replay(&mut sampler, Some(&mut replay)).unwrap();
            let second = sampler.tick();
            assert!((second.engines[0].gen_tokens_per_s.get().unwrap() - 1000.0).abs() < 0.001);
        }
    }
}
