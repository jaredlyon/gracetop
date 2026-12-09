# Contributing

Issues and pull requests are welcome. No contributor license agreement is required;
contributions are licensed under the project's Apache-2.0 license.

## Development

Use Linux, Rust 1.88 or newer, Cargo, and a native C linker. Install rustfmt and
Clippy for the checks below; CI uses Rust 1.99 for those tools and also tests the
1.88 minimum supported Rust version. Keep Cargo.lock committed. NVIDIA hardware,
NVML and root are not required for fixture/unit tests or offline replay.
Run commands from the repository root:

```sh
cargo build --locked
./target/debug/gracetop --replay tests/fixtures/waffle-vllm-tp2
./target/debug/gracetop --replay tests/fixtures/boysen-vllm-tp2 --json
```

Replay uses recorded inputs, not live host, NVML or engine reads. The historical
fixture directory names are not runtime host requirements.

Before submitting, format and run the same checks as CI:

```sh
cargo fmt
cargo fmt --check
cargo clippy --all-targets -- -D warnings
cargo test --locked
```

Collectors read through `Host` and `GpuSource`. Add small deterministic regression
tests with realistic fixture data, including unavailable and malformed inputs
where relevant. Tests must not contact live engines or depend on local `/proc`.

### Repository layout

| Path | Responsibility |
| --- | --- |
| `src/main.rs`, `src/config.rs` | CLI, recording/replay loop and configuration |
| `src/model.rs` | Shared snapshot, `Val<T>`, JSON serialization and history |
| `src/source/` | `Host`/`GpuSource` interfaces, real reads, NVML, fixtures and redaction |
| `src/collect/` | Memory, GPU, CPU, network, disk, thermal, engine and process collectors |
| `src/sampler.rs` | Sampling, collector state, timebase and history |
| `src/ui/` | Layout, keys, panels, rendering, themes and overlays |
| `src/replay_tests.rs`, `tests/fixtures/` | End-to-end snapshot assertions and recorded inputs |
| [METRICS.md](METRICS.md) | Contract for each metric's source, formula, units and limits |

### Visual checks

Use a disposable tmux session to check the replay at a known size. Remove
`NO_COLOR` and set truecolor explicitly so the launching environment cannot
silently turn colors off:

```sh
tmux -L gracetop-check new-session -d -s gracetop -x 200 -y 55 -c "$PWD" \
  'env -u NO_COLOR COLORTERM=truecolor TERM=xterm-256color ./target/debug/gracetop --replay tests/fixtures/waffle-vllm-tp2'
sleep 3
tmux -L gracetop-check capture-pane -e -p -t gracetop
tmux -L gracetop-check attach-session -t gracetop
```

Inspect layout and colors, open `h` and `t`, and scroll the overlays. Press `q`
to quit. Repeat at 120×40 and 80×24, and check `--color 256`, `--color 16`,
`--tty` and `--no-color`. If you detach rather than quit, clean up with:

```sh
tmux -L gracetop-check kill-session -t gracetop
```

### Adding or changing a metric

- Update [METRICS.md](METRICS.md) with the actual source, formula, units,
  unavailable behavior and limits. Compare hardware results with an independent
  source before claiming accuracy.
- Route reads through `Host` or `GpuSource`; update the model, sampler, UI,
  recording/replay and tests wherever the changed contract reaches.
- Use `Val<T>` for measurements that can be unavailable. Never display an unknown
  value as zero; preserve the reason. Keep the memory ledger equal to MemTotal,
  including a signed residual rather than clamping overlap away.
- Keep schema-version-1 JSON changes additive: preserve existing keys, types and
  units. Discuss breaking changes before implementing them.
- Document user-visible changes in [CHANGELOG.md](CHANGELOG.md).

### Recording and privacy

On a machine exhibiting the issue, record into a new or empty directory:

```sh
./target/debug/gracetop --record ./spark-fixture --steps 2
./target/debug/gracetop --replay ./spark-fixture --json
```

Increase `--steps` for longer histories. Redaction is on by default. Recording
rejects symlink paths and unsafe directory ownership/permissions; new directories
use mode `0700`. Never publish `--no-redact` recordings or credentials.

Inspect **all** recorded files before sharing or replacing a tracked fixture.
Redaction is not a general-purpose secret detector. Scan for known private
identifiers (grep exit status 1 means no matches, not a scan error):

```sh
grep -rIlE 'waffle|boysen|192\.168\.|100\.(87|80)\.|jlyon|snedpie|qwen-bench|qbench|chris|cs275|lxc\.payload|aitopatom|jared-homelab|spark-0[12]|10\.0\.[01]\.' ./spark-fixture
```

Also inspect model/container names, container IDs, usernames, hostnames and
arguments not covered by that list. Use neutral examples such as `example-spark`,
`example-model`, `example-container` and deterministic fake hexadecimal IDs.
Decode both address columns in recorded `/proc/net/tcp` and `tcp6`: Linux encodes
each 32-bit address word little-endian. Require only loopback, unspecified,
`192.0.2.0/24` or `2001:db8::/32` addresses. Text grep alone cannot check this.
Recorded `/proc/*/cmdline` must contain only the executable basename, with no
spaces or interior NULs. Explain fixture edits in the PR; preserve relationships
between process IDs and GPU-process records.

### Themes

Keep bundled `src/ui/themes/` files byte-identical to their cited btop revision,
including headers. New themes need provenance in [THEMES-NOTICE](THEMES-NOTICE)
and applicable copyright/license texts in [LICENSES/](LICENSES/).
Rendering changes must remain understandable without color.

## Non-negotiables

- Read-only: no system tuning, privileged writes, dependency installation or
  driver loading. Only `--record` writes files, inside its output directory.
- Network access is limited to HTTP GETs on `127.0.0.1` or a specific address
  this machine itself listens on (Docker publish), plus read-only Docker socket
  GETs. No telemetry, update checks, remote polling or inference requests.
- Never read machine serial files. Preserve recording redaction and reviewability.
- Identify sensors and CPU kinds by reported identity, not machine-specific
  hwmon indices or core-number assumptions.

## Pull requests

Use a feature branch and open a PR against `main`. Describe the problem and
before/after behavior, include relevant screenshots or redacted recordings, and
state which checks and hardware were exercised. CI must pass on hosted Linux
arm64 and x86_64 runners; no public-repository self-hosted runners are used.
Update every consumer of a shared model/source/collector/UI contract.
Hardware-dependent claims need real-hardware evidence, not just passing replay
tests. Release checks and publishing are documented in [RELEASING.md](RELEASING.md);
tagging and publication are maintainer actions.

## Report a hardware issue

Include the symptoms, gracetop version, kernel/driver version, terminal dimensions
for layout issues, and expected versus observed behavior. Hardware fixes need a
reproducible recording:

```sh
gracetop --record ./spark-fixture --steps 2
```

Increase `--steps` when the issue needs a longer counter history. Redaction is on
by default; inspect all files before sharing. Never attach private `--no-redact`
recordings or credentials to a public issue. Serial numbers are neither needed nor
collected. Explain any fixture edits so reviewers can judge their effect.
