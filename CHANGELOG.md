# Changelog

All notable changes to this project are documented here.
This file follows [Keep a Changelog](https://keepachangelog.com/en/1.1.0/),
and the project uses [Semantic Versioning](https://semver.org/spec/v2.0.0.html).

## [Unreleased]

## [0.2.1] - 2026-12-17

### Added

- Basalt engine kind (`basalt`): running/waiting slots and prompt/generation
  token rates from its JSON `/metrics` ([#14](https://github.com/jaredlyon/gracetop/pull/14)).
- README section inviting pull requests for engines and setups we haven't
  tested ([#14](https://github.com/jaredlyon/gracetop/pull/14)).

### Fixed

- A native API server whose GPU work runs in a child process it spawned (for
  example a Python front end launching the engine binary) now counts as
  GPU-owned, including when it listens only on a specific local IP. Such
  engines were missing from the engines panel ([#14](https://github.com/jaredlyon/gracetop/pull/14)).
- The `loading copy?` hint and warning only fire while host anon memory is
  still growing, so engines that keep weights or experts in host memory by
  design no longer warn permanently ([#14](https://github.com/jaredlyon/gracetop/pull/14)).

## [0.2.0] - 2026-12-09

### Added

- Engine kinds for LM Studio, NVIDIA NIM, Dynamo, mistral.rs, Lemonade and
  GPU-owned generic OpenAI-compatible servers
  ([#10](https://github.com/jaredlyon/gracetop/pull/10)).
- llama.cpp, SGLang and TRT-LLM identification without enabled metrics, plus
  default ports 1234, 8355, 8123, 9931 and 13305
  ([#10](https://github.com/jaredlyon/gracetop/pull/10)).
- Discovery of Docker ports published on a specific local IP
  ([#10](https://github.com/jaredlyon/gracetop/pull/10)).
- Discovery of native specific-IP listeners on default and configured ports
  ([#11](https://github.com/jaredlyon/gracetop/pull/11)).

### Changed

- TRT-LLM probing uses `/prometheus/metrics`, including
  `trtllm_kv_cache_utilization`, never its draining `/metrics` endpoint
  ([#10](https://github.com/jaredlyon/gracetop/pull/10)).
- Prometheus identification matches metric-name prefixes; known engine kinds
  reuse their appropriate metrics endpoint
  ([#10](https://github.com/jaredlyon/gracetop/pull/10)).
- Engine rows with one shared metrics-enablement reason show
  `metrics off: <reason>` instead of unavailable statistics
  ([#11](https://github.com/jaredlyon/gracetop/pull/11)).
- Path-like served model IDs ending in `.gguf` show the file name without
  `.gguf`; other path-like IDs are shortened; ordinary Hugging Face IDs stay
  intact. `/v1/models` prefers the first non-`default` ID whose status is
  absent or `loaded`, falling back to the first nonempty ID
  ([#11](https://github.com/jaredlyon/gracetop/pull/11)).
- Engines identified on GPU-owned non-default/non-configured ports remain
  probed while the same container or process lives, unless the connection is
  refused ([#11](https://github.com/jaredlyon/gracetop/pull/11)).

### Fixed

- Engines published on a specific local IP, including the Qwen4 Docker case,
  were invisible ([#10](https://github.com/jaredlyon/gracetop/pull/10)).
- An engine row without its own GPU owner no longer borrows the PID and
  container of a process serving another port
  ([#11](https://github.com/jaredlyon/gracetop/pull/11)).

## [0.1.0] - 2026-12-08

### Added

- Initial v0.1.0 read-only Linux TUI for NVIDIA GB10 / DGX Spark.
- Unified-memory ledger with a signed unaccounted residual, explicit GPU coverage,
  headroom, fragmentation, pressure, swap rates and session low-water mark.
- GPU throttle observations, CPU clusters, CX7/RDMA throughput, disk and thermal
  metrics, inference-engine discovery and process footprints with session peaks.
- Keyboard sorting/filtering, thermal/help overlays, adaptive layout and NO_COLOR.
- Versioned one-shot JSON, redacted bug-report recordings and offline replay.
- Optional TOML configuration, generated man page and Debian package metadata.
- arm64 and x86_64 GitHub-hosted CI.
- Snapshot-derived missing-data help for SMART, NVML, GB10 system power and
  root-only CPU frequency, with manual setup guidance for optional data sources
  ([#6](https://github.com/jaredlyon/gracetop/pull/6)).
- Additive JSON fields for observed frequency core counts, filesystem used bytes
  and unreadable sensors; `schema_version` remains 1
  ([#4](https://github.com/jaredlyon/gracetop/pull/4)).

### Changed

- Restyled the dashboard in btop's visual style: rounded title-tab boxes,
  gradient history graphs and meters, per-core and per-process CPU graphs.
- Moved alerts onto the affected panel borders instead of a separate alert row.
- Added btop's Default palette and ten bundled themes, selectable through config
  or `--theme`; `--list-themes` lists them. Added `--color` and `--tty` rendering
  overrides, while preserving `NO_COLOR` and `--no-color`.
- Increased session history to 1000 samples per series, with ten samples per
  process and pruning when cores, processes or engines disappear.
- Process CPU% and mini graphs now default to whole-CPU share (per-core usage
  divided by online cores). Config `proc_per_core = true` or `--proc-per-core`
  restores top-style per-core display; JSON process CPU% remains per-core.
- Added a blank row between CPU cluster groups when space permits and a
  total-CPU history graph when at least two spare rows remain.
- Help and thermal/SMART overlays scroll with ↑/↓, PgUp/PgDn and Home/End.
- Clarified GPU allocation, anonymous/unused memory, large free blocks, session
  lows/peaks and heavily busy CPU labels; engine names use served model IDs
  without crowding out statistics ([#4](https://github.com/jaredlyon/gracetop/pull/4)).
- Reduced sensor I/O with per-tick shared reads and a 60-second retry delay after
  failures; a recovered sensor can take up to a minute to reappear
  ([#5](https://github.com/jaredlyon/gracetop/pull/5)).
- Improved swap usage visibility, network link/omitted-interface labels,
  unreadable-sensor markers, container/process names and memory colors
  ([#5](https://github.com/jaredlyon/gracetop/pull/5)).
- Lowered the minimum supported Rust version to 1.88, with arm64/x86_64 MSRV CI.
- Documented CLI flag limits and incompatible modes, binary glibc requirements,
  tested hardware, and the contribution and release procedures.
- Updated release/CI actions to Node 24 and replaced identifying test-fixture
  values with neutral examples.

### Fixed

- Expanded recording privacy: IPv6 and hexadecimal socket addresses, short
  usernames at word boundaries, setproctitle arguments, text GPU UUIDs, non-socket
  fd targets, ComfyUI prompts/arguments and identifying cgroup path components.
- Hardened recording-directory ownership/write-permission checks, private
  directory creation and symlink refusal; recording write failures are surfaced.
- Restricted replay reads to regular, non-symlink files of at most 64 MiB each;
  replay uses measured per-step intervals and resets state when looping.
- Corrected CPU counter-reset handling, GPU allocation deduplication and query
  error reporting, network/disk rate baselines, and engine request aggregation,
  ownership, token-counter resets and stale-cache expiry.
- Fixed narrow-panel rendering, per-direction network source labels and separate
  wide-layout RDMA/netdev rates; preserved memory headroom/residual visibility
  and low-water timestamp seconds when space permits.
- Corrected observed CPU-frequency averages and unavailable reasons, filesystem
  usage excluding reserved free blocks, current network-rate labels, and thermal
  sensor selection; excluded ACPI fan-state power ratings from system power
  ([#4](https://github.com/jaredlyon/gracetop/pull/4),
  [#5](https://github.com/jaredlyon/gracetop/pull/5)).
- Restored the terminal before exiting on SIGTERM or SIGINT in TUI mode. A second delivery of the same signal, or SIGHUP, terminates immediately without terminal cleanup.
- Included Debian copyright metadata and the complete Gruvbox MIT/X11 license.

[Unreleased]: https://github.com/jaredlyon/gracetop/compare/v0.2.1...HEAD
[0.2.1]: https://github.com/jaredlyon/gracetop/compare/v0.2.0...v0.2.1
[0.2.0]: https://github.com/jaredlyon/gracetop/compare/v0.1.0...v0.2.0
[0.1.0]: https://github.com/jaredlyon/gracetop/releases/tag/v0.1.0
