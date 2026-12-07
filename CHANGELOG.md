# Changelog

All notable changes to this project are documented here.
This file follows [Keep a Changelog](https://keepachangelog.com/en/1.1.0/),
and the project uses [Semantic Versioning](https://semver.org/spec/v2.0.0.html).

## [Unreleased]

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

### Changed

- Restyled the dashboard in btop's visual style: rounded title-tab boxes,
  gradient history graphs and meters, per-core and per-process CPU graphs.
- Moved alerts onto the affected panel borders instead of a separate alert row.
- Added btop's Default palette and ten bundled themes, selectable through config
  or `--theme`; `--list-themes` lists them. Added `--color` and `--tty` rendering
  overrides, while preserving `NO_COLOR` and `--no-color`.
- Increased session history to 1000 samples per series, with ten samples per
  process and pruning when cores, processes or engines disappear.

[Unreleased]: https://github.com/jaredlyon/gracetop/commits/main
