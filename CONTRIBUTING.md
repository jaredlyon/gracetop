# Contributing

Issues and pull requests are welcome. No contributor license agreement is required;
contributions are licensed under the project's Apache-2.0 license.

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

## Development

Use Rust 1.99 or newer and a feature branch; open a PR against `main`.
Keep Cargo.lock committed. Before submitting:

```sh
cargo fmt --check
cargo clippy --all-targets -- -D warnings
cargo test --locked
```

Collectors read through `Host` and `GpuSource`, so fixture/unit tests must work
without NVIDIA hardware or root. Add small deterministic regression tests with
realistic fixture data, including unavailable and malformed inputs where relevant.
Do not make tests contact live engines or depend on local `/proc` contents.

## Non-negotiables

- Read-only: no system tuning, privileged writes or POST requests; engine discovery
  stays on localhost or the read-only Docker API paths.
- Unknown measurements stay unknown with a reason, never a plausible zero.
- The memory ledger reconciles to MemTotal; never clamp away a negative residual.
- Never read machine serial files. Preserve recording redaction and reviewability.
- Identify sensors and CPU kinds by their reported identity, not machine-specific
  hwmon indices or core-number assumptions.
- Make alerts understandable without color; document changed metrics in METRICS.md
  and user-visible behavior in CHANGELOG.md.

Changes to shared model/source/collector/UI contracts must update every consumer.
Before a release, manually smoke-test both Sparks, JSON/record/replay, normal-user
permissions and small/large terminals. PR CI uses GitHub-hosted Linux arm64 and
x86_64 runners; no public-repository self-hosted runners.
