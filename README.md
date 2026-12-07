# gracetop

A read-only terminal monitor for NVIDIA GB10 / DGX Spark unified memory.
Linux arm64 and x86_64; Rust 1.99 or newer to build.

GB10 shares one physical memory pool between CPU and GPU. A single “used” number
cannot tell you who holds it. gracetop reconciles the pool into a ledger and keeps
what it cannot account for visible, rather than calling the remainder “CPU” or “OS”.

```text
MEMORY 121.7 GiB unified
GPU 71.9 GiB | apps 15.0 GiB | shm 0.6 GiB | kernel 1.4 GiB
cache 8.7 GiB | unaccounted 3.2 GiB | free 20.8 GiB
available 28.4 GiB | large free blocks | lowest available this session
```

This is a real GB10 reading, rounded for display. The byte-level ledger reconciles
to MemTotal; rounding and non-atomic source reads can make displayed totals differ.
A negative residual is shown as overlap, never hidden. MemAvailable is a separate
headroom estimate, **not** another segment of the bar.

One screen also shows GPU utilization/clocks/power and throttle observations,
MIDR-identified CPU clusters, CX7 netdev **and RDMA** throughput, disk/filesystem
usage, thermals, inference engines and processes sorted by RSS + GPU allocation.
No root required. Missing NVML does not disable the host panels.

## Install

Distribution channels below start **from v0.1.0**; they are not a claim that a release
has already been published. Get artifacts from
[GitHub Releases](https://github.com/jaredlyon/gracetop/releases).

- **Release tarball:** choose Linux `aarch64` (DGX Spark) or `x86_64`, verify its
  published checksum/signature, extract it and put `gracetop` in `~/.local/bin`.
- **Debian package:** download the matching `.deb`, then `sudo apt install ./gracetop_*.deb`.
- **Installer:** download the release's cargo-dist installer, inspect it, then run
  `sh ./gracetop-installer.sh`. It installs into `~/.local/bin`, without sudo.
- **crates.io:** `cargo install gracetop --locked` (Rust 1.99+).
- **Homebrew:** `brew install jaredlyon/tap/gracetop` on a supported Linux host.

NVIDIA's driver and NVML are provided by the host, not bundled. Release binaries
use glibc, not musl. On non-GB10 NVIDIA machines dedicated VRAM is shown separately.

To build from source:

```sh
cargo build --release --locked
./target/release/gracetop
```

## Usage

```sh
gracetop
gracetop --interval 500
gracetop --config ./config.toml
gracetop --no-color
gracetop --json
gracetop --record ./spark-fixture --steps 2
gracetop --replay ./spark-fixture
gracetop --replay ./spark-fixture --json
gracetop --man > gracetop.1
gracetop --version
```

`--json` takes two samples one interval apart and prints the second as a single
JSON document. It contains `schema_version`; metric keys carry units. Unknowns
are `{"unavailable":"reason"}`, not invented zeros. Inspect [METRICS.md](METRICS.md)
for each number's source and limits.

| Key | Action |
| --- | --- |
| `q`, `Ctrl-C` | Quit |
| `s` | Cycle process sort: footprint, GPU, CPU, RSS, PID |
| `/` | Edit a case-insensitive process filter |
| `Enter` | Keep filter and stop editing |
| `Esc` | Clear filter / close overlay |
| `t` | Toggle full thermal and SMART details |
| `h`, `?` | Toggle help and memory legend |
| `+`, `=` | Double the interval (slower) |
| `-` | Halve the interval (faster) |

Intervals are clamped to 100–60000 ms in the TUI; invalid CLI/config intervals
are rejected. Resize redraws immediately. `NO_COLOR` or `--no-color` disables
colors; distinct ledger glyphs and labelled alerts still convey meaning.

Configuration is optional: `$XDG_CONFIG_HOME/gracetop/config.toml`, otherwise
`~/.config/gracetop/config.toml`. gracetop never creates or rewrites it.
An explicit `--config` must exist and parse. Example:

```toml
interval_ms = 1000
engine_ports = [9000]
mem_crit_psi_full_avg10 = 5.0
mem_crit_available_bytes = 4294967296
mem_warn_psi_some_avg10 = 10.0
mem_warn_available_frac = 0.10
```

CLI `--interval` overrides the configured interval.

### Bug-report fixtures

```sh
gracetop --record ./spark-fixture --steps 2
# Inspect the files before sharing them, then reproduce without NVIDIA hardware:
gracetop --replay ./spark-fixture --json
```

Recording refuses a non-empty output directory. By default it redacts hostnames,
non-loopback IPv4 addresses, MAC addresses, usernames, command-line arguments and
GPU UUIDs, and prints what it removed. Serial-number files are never read.
**Inspect recordings before publishing:** redaction is not a general-purpose
secret detector. Use `--no-redact` only when you deliberately want private raw
fixtures. `--steps` and `--no-redact` require `--record`.

Replay cycles recorded steps, uses their recorded counter interval, and performs
no live host, NVML or endpoint reads. Sparklines and process peaks are in memory
only; neither normal TUI mode nor JSON mode writes a history file.

## What gracetop does not claim

See [METRICS.md](METRICS.md) for every field's source, formula, unavailable reason, and limits.

- Headroom and large free blocks are **not** a “will this model fit” prediction.
- NVML process allocations can be partial; coverage is explicit. GPU allocation
  is not host RSS and is not silently zero when inaccessible.
- Footprint = RSS + known GPU allocation is a sorting aid, not exclusive physical
  ownership; shared pages and overlapping observations can affect totals.
- GPU power is not system power. Optional hwmon power rails keep their own labels.
- An idle power-cap bit is not a throttle alert; load must meet the threshold.
- PSI is reported in the kernel's percent units, and vLLM KV fractions are
  converted to percent. Free swap is never added to memory headroom.
- Root-only SMART signals say “needs root”. Access is never elevated.
- No telemetry, update checks, remote peer polling or tuning. Only loopback HTTP
  GETs and Docker-socket GETs are used for engine discovery. No system settings
  or devices are changed. Only `--record` writes files, inside its output directory.

## Packaging

The Debian package consumes a generated man page. The release packaging sequence
must generate it before invoking cargo-deb:

```sh
cargo build --release --locked
./target/release/gracetop --man > target/gracetop.1
cargo deb --no-build
```

CI runs fmt, clippy and fixture/unit tests on GitHub-hosted arm64 and x86_64 Linux
runners. Before a release, smoke-test both Sparks with real NVML and engine data.

## Contributing and license

Issues and PRs are welcome; see [CONTRIBUTING.md](CONTRIBUTING.md).
Licensed under [Apache-2.0](LICENSE). Changes are tracked in [CHANGELOG.md](CHANGELOG.md).
