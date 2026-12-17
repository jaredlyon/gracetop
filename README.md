# gracetop

[![crates.io](https://img.shields.io/crates/v/gracetop.svg)](https://crates.io/crates/gracetop)
[![CI](https://github.com/jaredlyon/gracetop/actions/workflows/ci.yml/badge.svg?branch=main)](https://github.com/jaredlyon/gracetop/actions/workflows/ci.yml)
[![License: Apache-2.0](https://img.shields.io/badge/license-Apache--2.0-blue.svg)](LICENSE)

A read-only, btop-style monitor for DGX Spark / GB10.
Linux arm64 and x86_64; Rust 1.88 or newer to build.

**Tested on:** NVIDIA DGX Spark and Gigabyte AI TOP ATOM (GB10, aarch64).
x86_64 builds and passes CI, not yet tested on NVIDIA hardware.

Visual style and themes from btop (https://github.com/aristocratos/btop), Apache-2.0;
gracetop is not affiliated with btop.

GB10 shares one physical memory pool between CPU and GPU. A single “used” number
cannot tell you who holds it. gracetop reconciles the pool into a ledger and keeps
what it cannot account for visible, rather than calling the remainder “CPU” or “OS”.

## Screenshots

![gracetop default theme at 200×55](docs/screenshots/default-200x55.png)

![gracetop default theme at 120×40](docs/screenshots/default-120x40.png)

Default theme replaying a redacted recording from a DGX Spark running a 2-node
vLLM benchmark. The hostname appears as `gracetop-host` because recordings are
redacted by default.

```text
gracetop · spark · NVIDIA DGX Spark · 1.0s
╭─┐mem┌─────────────────────────────────────┐121.7G unified┌─╮
│███████████████████████▓▓▓▓▓▞▒░░░░????········              │
├─GPU alloc:─71.9G──anon:─15G──cache:─8.7G──unused:─20.8G──────┤
│ ⣀⣀⣀⣤⣶⣿          ⣀⣀⣀⣀             ⣀⣀⣤⣤           ⣀⣀⣀⣀    │
│▞shm 0.6G ▒kernel 1.4G ?unaccounted 3.2G · available 28.4G   │
╰───────────────────────────────────────────────────────────╯
╭─┐gpu┌──────────────────────╮╭─┐cpu┌───────────────────────╮
│ ⣀⣀⣤⣶⣿⣿  util 96%  P0      ││CPU ■■■■■■···· 25%           │
╰────────────────────────────╯╰─────────────────────────────╯
╭─┐net┌─────────────╮╭─┐disk┌──────────╮╭─┐thermal┌─────────╮
│▼ RDMA  ▲ RDMA     ││/ ■■■■■·····    ││TGPU 70°C          │
╰───────────────────╯╰────────────────╯╰───────────────────╯
╭─┐engines┌─────────────────────────────────────────────────╮
│vllm:8000 model  KV ■■■■■····· 50%  run 1 wait 0  50 tok/s   │
╰───────────────────────────────────────────────────────────╯
╭─┐proc┌─┐sort:footprint┌────────────────────────────────────╮
│PID   USER  NAME   CPU%  RSS   GPU    FOOTPRINT              │
│123   user  vllm   100%  1G    71.9G  72.9G                  │
╰───────────────────────────────────────────────────────────╯
```

Illustrative screen; the memory amounts are a real GB10 reading, rounded for
display. The byte-level ledger reconciles to MemTotal; rounding and non-atomic
source reads can make displayed totals differ.
A negative residual is shown as overlap, never hidden. MemAvailable is a separate
headroom estimate, **not** another segment of the bar.

One screen also shows GPU utilization/clocks/power and throttle observations,
MIDR-identified CPU clusters, CX7 throughput, disk/filesystem usage, thermals,
inference engines and processes sorted by RSS + GPU allocation. The NET box
shows RDMA and netdev (`eth`) rates separately when wide enough; narrower views
prefer RDMA per direction, falling back to netdev. Only tight compact same-source
link lines drop `rdma`/`eth` source labels before nominal speed; `+N more` marks
interface lines omitted for lack of rows. JSON exposes both counter domains independently.
No root required. Missing NVML does not disable the host panels.

The CPU box separates the X925/A725 groups with a blank line when space permits,
and uses at least two remaining rows for a total-CPU history graph. Its
`busy≥95%` tab counts heavily busy cores, not CPU affinity. Process CPU%
and mini graphs default to a share of the whole CPU: per-core usage divided by
the online core count. Use `--proc-per-core` or `proc_per_core = true` in config
for top-style per-core percentages (one busy core = 100%). JSON
`processes[].cpu_pct` always stays per-core, regardless of that display setting.

The engines panel recognizes vLLM (`vllm`), SGLang (`sglang`), llama.cpp
(`llamacpp`), TensorRT-LLM (`trtllm`), Ollama (`ollama`), ComfyUI (`comfyui`),
LM Studio (`lmstudio`), NVIDIA NIM (`nim`), Dynamo (`dynamo`), mistral.rs
(`mistralrs`), Lemonade (`lemonade`), and Basalt (`basalt`). A GPU-owned
OpenAI-compatible port can also show a generic `openai` row; a native API
server counts as GPU-owned when it spawned the GPU worker process (for example
a Python front end that launches the engine binary). Ollama shows resident
models and LM Studio shows loaded model IDs, not request/KV/token metrics.
Default/configured ports
also cover native engines listening only on a specific local IP. Once an engine
is identified on a GPU-owned non-default/non-configured port, probing continues
while the same container or process lives, unless the connection is refused.
Rows with a shared metrics-enablement reason show `metrics off: <reason>`;
path-like model IDs are shortened, and `/v1/models` prefers loaded,
non-`default` IDs. See [Engines in METRICS.md](METRICS.md#engines) for the exact
selection rules, detection, default ports, and unsupported fields. Your engine
missing? See [Help recognize more engines](#help-recognize-more-engines).

## Install

Distribution channels below start **from v0.1.0**; they are not a claim that a release
has already been published. Get artifacts from
[GitHub Releases](https://github.com/jaredlyon/gracetop/releases).

- **Release tarball:** choose Linux `aarch64` (DGX Spark) or `x86_64`, verify its
  published checksum/signature, extract it and put `gracetop` in `~/.local/bin`.
- **Debian package:** download the matching `.deb`, then `sudo apt install ./gracetop_*.deb`.
- **Installer:** download the release's cargo-dist installer, inspect it, then run
  `sh ./gracetop-installer.sh`. It installs into `~/.local/bin`, without sudo.
- **crates.io:** `cargo install gracetop --locked` (Rust 1.88+).
- **Homebrew:** `brew install jaredlyon/tap/gracetop` on a supported Linux host.

NVIDIA's driver and NVML are provided by the host, not bundled. Release binaries
require **glibc ≥ 2.35 (Ubuntu 22.04 / DGX OS or newer)**, not musl.
On non-GB10 NVIDIA machines dedicated VRAM is shown separately.

To build from source, use Rust 1.88 or newer (the minimum supported Rust version):

```sh
cargo build --release --locked
./target/release/gracetop
```

## Optional data sources

Press `h` for the current snapshot's **missing data** section: unavailable
metrics with a known remedy. Other unsupported or temporarily unavailable
measurements still show `n/a`; see [METRICS.md](METRICS.md).
gracetop never installs dependencies, loads drivers, changes permissions, or
runs the commands below. These are optional, manual administrator choices.

| Data | Optional source or access |
| --- | --- |
| GPU metrics | Install your distribution's NVIDIA driver, which supplies `libnvidia-ml.so.1` (NVML). Host panels work without it. The library is in versioned driver packages on Ubuntu, not a stable `libnvidia-ml1` package. |
| Container names and published engine ports | Docker socket access; an administrator can use `sudo usermod -aG docker "$USER"`, then re-login. **Docker-group access is root-equivalent.** A missing name does not prove a permission failure, so it is not reported as one in help. |
| SMART health and root-only CPU frequency reads | Run `sudo "$(command -v gracetop)"` (the full path also works for `~/.local/bin` installs). Root is not required for normal monitoring; gracetop never elevates itself. |
| GB10 system power | The third-party, out-of-tree [spbm kernel driver](https://github.com/antheas/spark_hwmon) requires root to install/load. It is untested on Gigabyte AI TOP ATOM. gracetop automatically reads its `sys_total`, `soc_pkg` and `dc_input` hwmon rails when available. NVML reports GPU power only. |

### SMART permissions: a udev group is not enough

An opt-in `nvme-read` group/udev rule granting read access to `/dev/nvme0`
**does not unlock gracetop's SMART health reads**, so no such rule is recommended
here. gracetop currently attempts SMART only when its effective UID is zero.
It opens the controller read-only and issues `NVME_IOCTL_ADMIN_CMD` with Get Log
Page (opcode `0x02`, SMART log `0x02`), rather than invoking `nvme-cli` or
`smartmontools`.

In [Linux 7.0's `nvme_cmd_allowed`](https://github.com/torvalds/linux/blob/v7.0/drivers/nvme/host/ioctl.c#L18-L94),
controller admin commands (`ns == NULL`) require `CAP_SYS_ADMIN`, except a
limited set of Identify commands. Get Log Page is not an exception: file mode
`0640` and group membership alone are insufficient. Do not grant
`CAP_SYS_ADMIN` to gracetop as a workaround; it is a broad privilege.
NVMe controller access with the required privilege also allows admin commands
that can modify the drive, even when the device was opened read-only.
Use `sudo "$(command -v gracetop)"` only if you accept running the monitor as root.

## Usage

```sh
gracetop
gracetop --interval 500
gracetop --config ./config.toml
gracetop --no-color
gracetop --theme nord
gracetop --list-themes
gracetop --color 256
gracetop --tty
gracetop --proc-per-core
gracetop --json
gracetop --record ./spark-fixture --steps 2
gracetop --replay ./spark-fixture
gracetop --replay ./spark-fixture --json
gracetop --man > gracetop.1
gracetop --version
```

`--json` takes two samples one interval apart and prints the second as a single
JSON document. It contains `schema_version`; metric keys carry units.
Measurements represented by `Val<T>` support `{"unavailable":"reason"}`.
Some numeric fields use zero fallbacks and discovery can return empty lists;
see [METRICS.md](METRICS.md#reading-the-tables) for these exceptions and each
number's source and limits.

| Key | Action |
| --- | --- |
| `q`, `Ctrl-C` | Quit |
| `s` | Cycle process sort: footprint, GPU, CPU, RSS, PID |
| `/` | Edit a case-insensitive process filter |
| `Enter` | Keep filter and stop editing |
| `Esc` | Clear filter / close overlay |
| `t` | Toggle full thermal and SMART details |
| `h`, `?` | Toggle help and memory legend |
| `↑`, `↓` | Scroll the open help or thermal/SMART overlay one line |
| `PgUp`, `PgDn` | Scroll the open overlay one page |
| `Home`, `End` | Jump to the start/end of the open overlay |
| `+`, `=` | Double the interval (slower) |
| `-` | Halve the interval (faster) |

Intervals are clamped to 100–60000 ms in the TUI; invalid CLI/config intervals
are rejected. Resize redraws immediately. `NO_COLOR` or `--no-color` disables
colors; distinct ledger glyphs and labelled alert tabs on panel borders still convey meaning.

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
theme = "Default"
color = "auto"
graph_symbol = "braille"
proc_per_core = false
```

CLI `--interval`, `--theme` and `--color` override their configured values.
`--proc-per-core` enables per-core process CPU display even if config disables it.

### Themes and terminal rendering

`theme = "Default"` selects btop's built-in Default palette. Use `--theme NAME`
to override it or `--list-themes` to print available names without starting the
monitor. Unknown theme names are startup errors in TUI mode.

Bundled themes: `dracula`, `nord`, `gruvbox_dark`, `tokyo-night`, `solarized_dark`,
`everforest-dark-medium`, `onedark`, `flexoki-dark`, `kanagawa-wave`, `night-owl`.
Only bundled themes are loaded; installed btop themes are not read. See
[THEMES-NOTICE](THEMES-NOTICE) and [LICENSES/](LICENSES/) for provenance and licenses.

`color = "auto"` detects truecolor, 256 colors or 16 colors; `--color` (or the
`color` config key) can force `truecolor`, `256` or `16`. `NO_COLOR` and
`--no-color` take precedence. Graphs use `graph_symbol = "braille"` by default,
with `"block"` and `"tty"` alternatives. A real Linux console or `--tty` uses
square corners, btop's 16-color tty palette and tty graph symbols.

### Bug-report fixtures

```sh
gracetop --record ./spark-fixture --steps 2
# Inspect the files before sharing them, then reproduce without NVIDIA hardware:
gracetop --replay ./spark-fixture --json
```

Recording refuses a non-empty output directory or a symlink in the fixture path.
An existing output directory must be owned by your effective user and must not
be world-writable; group-write is allowed only for your own effective group.
New directories are created with mode `0700`.

Default redaction replaces the local hostname and aliases from `/etc/hosts`,
non-loopback/non-unspecified IPv4 and IPv6 addresses (including hexadecimal
addresses in `/proc/net/tcp{,6}`), MAC addresses, and GPU UUIDs, including UUIDs
embedded in text. Usernames found in `/etc/passwd` with UID ≥1000, except UID
65534 (`nobody`), are replaced at word boundaries, including short names;
passwd home-directory and GECOS fields are removed. Process command lines retain
only the executable basename, including when setproctitle embeds arguments in
the first field. Only socket targets are retained from process fd links.
Cgroup paths retain only recognized container-ID components (or `/` without one).
ComfyUI bodies retain only the system marker and queue lengths, not prompts or
arguments. Recording prints the categories it removed; serial-number files are
never read.
**Inspect recordings before publishing:** redaction is not a general-purpose
secret detector. Use `--no-redact` only when you deliberately want private raw
fixtures. `--steps` and `--no-redact` require `--record`.

Replay cycles recorded steps and performs no live host, NVML or endpoint reads.
Fixture reads reject symlinks and non-regular files and cap each file at 64 MiB.
Recordings store measured tick-to-tick intervals in `meta.json`'s `step_dt_ms`;
replay uses these for counter rates and a virtual sample clock, falling back to
`dt_ms` for older fixtures. Changing the TUI refresh interval does not change
that recorded timebase. Wrapping to the first step resets collector state and
histories. Graph histories keep up to 1000 samples per series (10 per process);
histories and process peaks are in memory only. Neither normal TUI mode nor JSON
mode writes a history file.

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
- No telemetry, update checks, remote peer polling or tuning. Only HTTP GETs to
  loopback, or to an address this machine itself listens on, plus Docker-socket
  GETs are used for engine discovery. Specific-IP Docker bindings and native
  listeners require a matching local LISTEN socket; traffic never leaves this
  machine. No system settings or devices are changed. Only `--record` writes
  files, inside its output directory.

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

## Help recognize more engines

Engine recognition is checked on real DGX Spark deployments of vLLM, SGLang,
llama.cpp, TensorRT-LLM, Ollama, LM Studio, mistral.rs, Dynamo, Lemonade,
Basalt, and a generic OpenAI-compatible server. NIM and ComfyUI follow their
documentation but haven't been run on real deployments. Plenty of setups have
never been tried at all: other engines, Kubernetes or Podman, Docker with
`userland-proxy=false`,
multi-node launchers, wrappers that put the API and the GPU worker in different
processes, or endpoints behind authentication. If gracetop shows no row, the
wrong kind, or `n/a` where your engine has the number, a pull request is very
welcome, especially from people running hardware or software we don't have.

A good engine PR:

- Identifies the engine from what it already serves passively: an ownership
  marker in `/v1/models`, metric-name prefixes, or a documented status endpoint.
  Probing stays HTTP GET only, to this machine, with no inference, POST,
  model loading, or reads that drain a queue (TensorRT-LLM's `/metrics` does).
- Adds the detection in `src/collect/engines.rs` (and a process tag in
  `engine_tag` in `src/collect/procs.rs` if the binary has a distinctive name),
  with unit tests built from real responses that use neutral identifiers.
- Updates the engine list above and [Engines in METRICS.md](METRICS.md#engines).
- Says which engine version and launch command you tested, and attaches a
  redacted `gracetop --record` capture or the relevant endpoint responses.

Not ready to write code? Open an issue with the same details. Everything else
is in [CONTRIBUTING.md](CONTRIBUTING.md).

## Contributing and license

Issues and PRs are welcome; see [CONTRIBUTING.md](CONTRIBUTING.md).
Licensed under [Apache-2.0](LICENSE). Changes are tracked in [CHANGELOG.md](CHANGELOG.md).
