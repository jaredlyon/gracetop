# Releasing gracetop

Release from `main`, using a stable `vX.Y.Z` tag matching `Cargo.toml`. Do not move or reuse a published tag. No publishing happens from pull requests, and no self-hosted runner is used.

## One-time setup

1. Create and initialize the public Homebrew tap (do this manually, not during a release):

   ```sh
   gh repo create jaredlyon/homebrew-tap --public --add-readme --description 'Homebrew formulae maintained by Jared Lyon'
   ```

2. In GitHub's personal access token settings, create a fine-grained token owned by `jaredlyon`, restricted to **only** `homebrew-tap`, with **Contents: read and write**. Set an expiry and renew it before expiry. The repository's built-in `GITHUB_TOKEN` cannot push to the separate tap repository. Save it as an Actions secret on **gracetop**, using the interactive prompt so the token does not enter shell history:

   ```sh
   gh secret set HOMEBREW_TAP_TOKEN --repo jaredlyon/gracetop
   ```

3. Enable Actions and artifact attestations for the public repository. Allow the release workflow's requested Contents, ID token and Attestations permissions. No cosign private key or signing secret is needed: GitHub OIDC supplies the short-lived signing identity.
4. Merge both release workflows and `.github/build-setup.yml` into the default branch, **main**, before the first tag. GitHub only dispatches `workflow_run` workflows already present on the default branch. Repository rulesets protect `main` and restrict creation of `v*` tags to maintainers; keep these protections enabled so privileged release workflows never run unreviewed code.
5. Ensure your crates.io account owns or can publish `gracetop`, and authenticate locally with `cargo login` (or the configured credential provider). crates.io publication is intentionally manual.

## Prepare the release

1. Land the release changes in `main`: update the package version and `Cargo.lock`, move the changelog's Unreleased entries into a dated version, and declare the intended stable MSRV in `rust-version`. Keep the JSON schema version independent.
2. Complete normal PR CI and manually smoke-test on **both Sparks**, as required by the design: open the TUI, inspect GPU/memory/engine panels, quit cleanly, inspect `gracetop --json`, and check `gracetop --man`. Do not assume hosted runners exercise GB10 hardware.
3. Install the pinned release tooling and regenerate the managed workflow:

   ```sh
   cargo install cargo-dist --version 0.34.0 --locked
   cargo install cargo-deb --version 3.8.0 --locked
   dist generate
   dist plan
   ```

   Commit any generated change through the normal PR process before tagging. Do not hand-edit `.github/workflows/release.yml`; its configuration is `dist-workspace.toml`. Keep every action pinned to a full commit SHA. To update a pin, resolve `gh api repos/OWNER/REPO/git/ref/tags/TAG` and dereference `.object` through `git/tags/SHA` while its type is `tag`.

   The plan must contain both GNU/Linux `.tar.xz` archives, each with `gracetop.1`, `gracetop-installer.sh`, `gracetop.rb`, and checksums. The `.deb` packages and signed combined checksum list are added by the second workflow, not listed by `dist plan`.

## Tag and watch both workflows

From a clean, up-to-date main checkout after those changes merge:

```sh
git switch main
git pull --ff-only
version=0.1.0 # Set to Cargo.toml's version.
git tag -a "v$version" -m "gracetop $version"
git push origin "v$version"
gh run list --repo jaredlyon/gracetop --workflow release.yml
```

Watch the run for that tag with `gh run watch RUN_ID --exit-status`. Then locate and watch its follow-on run:

```sh
gh run list --repo jaredlyon/gracetop --workflow release-extras.yml
gh run watch EXTRAS_RUN_ID --exit-status
gh release view "v$version" --repo jaredlyon/gracetop
```

The first workflow builds native `aarch64-unknown-linux-gnu` on `ubuntu-22.04-arm` and `x86_64-unknown-linux-gnu` on `ubuntu-22.04`, generates the man page from the native binary, publishes the GitHub Release with attestations, and pushes the formula to the tap. These are glibc builds, not musl: NVML is loaded at runtime. Building on 22.04 sets the glibc floor at 2.35, so binaries and .debs run on Ubuntu 22.04 (and DGX OS) and newer.

After **Release** succeeds, **Release extras** validates the stable tag and resolves annotated tags to verify the upstream run's exact commit. It checks out that commit on both native architectures, builds `.deb` packages with `cargo-deb --no-build`, includes `target/gracetop.1`, and uploads them. Its final job downloads all published assets, produces `SHA256SUMS` covering every asset except itself and its signature bundle, attests the Debian packages, signs the checksum list keylessly, verifies the signature, and uploads `SHA256SUMS.sigstore.json`.

A release is **not complete** until both workflows succeed and both `.deb` files, `SHA256SUMS`, and its Sigstore bundle are present. There is a short interval when the first workflow's release is visible without the extras. If the first workflow fails, fix its cause before retrying it. If only extras fails, rerun the failed extras jobs; uploads replace the same filenames and recompute checksums. Never retry an old extras run after moving its tag. Do not edit release assets manually after signing; rerun extras if assets need replacing.

`release.yml` root permission is cargo-dist's `contents:write` (dist 0.34 cannot scope it); the workflow runs only on tag push.

The generated workflow recognizes additional cargo-dist SemVer tag forms, but this project's release procedure and extras gate accept only stable `vX.Y.Z` tags. The separate extras workflow avoids a cargo-dist 0.34 custom-job generation defect (`$/` instead of `./` in reusable workflow paths), preserving one-command regeneration without `allow-dirty`.

### Runner retirement

GitHub's `ubuntu-22.04` and `ubuntu-22.04-arm` runners
[retire on 2027-04-17](https://github.com/actions/runner-images/issues/14254).
Before migrating release runners, preserve the glibc 2.35 floor with an
older-glibc build environment, or explicitly raise and document the runtime
requirement. Update both `dist-workspace.toml` (then regenerate `release.yml`)
and `release-extras.yml`; newer runners alone do not preserve compatibility.

### Known release annotations

Homebrew style warnings about a missing `test do` block and inlinable helpers come from
[cargo-dist 0.34.0's generated formula](https://github.com/axodotdev/cargo-dist/blob/294c1b25d372d86e74cafead8469b9f36d02da29/cargo-dist/templates/installer/homebrew.rb.j2#L59-L107).
They are non-fatal; this version has no formula-test or helper-inlining configuration.

## Verify before announcing

Download the complete release into an empty directory (install cosign 3.x separately from its official distribution):

```sh
version=0.1.0
mkdir "gracetop-verify-$version"
cd "gracetop-verify-$version"
gh release download "v$version" --repo jaredlyon/gracetop
cosign verify-blob \
  --bundle SHA256SUMS.sigstore.json \
  --certificate-identity-regexp '^https://github.com/jaredlyon/gracetop/\.github/workflows/release-extras\.yml@refs/heads/main$' \
  --certificate-oidc-issuer https://token.actions.githubusercontent.com \
  SHA256SUMS
sha256sum --check SHA256SUMS
```

Do not skip the certificate identity or issuer checks. The identity is **main's `release-extras.yml`**, not the tag: `workflow_run` executes the trusted default-branch workflow. The extras gate independently binds the build checkout to the upstream tag's commit. The bundle contains the certificate, signature and transparency-log verification material; there are no separate `.sig` / `.pem` files.

Check GitHub artifact attestations, archive contents and Debian metadata too:

```sh
for target in aarch64-unknown-linux-gnu x86_64-unknown-linux-gnu; do
  gh attestation verify "gracetop-$target.tar.xz" --repo jaredlyon/gracetop
  tar -tf "gracetop-$target.tar.xz" | grep '/gracetop.1$'
done
for arch in arm64 amd64; do
  gh attestation verify "gracetop_${version}_${arch}.deb" --repo jaredlyon/gracetop
  dpkg-deb --field "gracetop_${version}_${arch}.deb" Package Version Architecture
  dpkg-deb --contents "gracetop_${version}_${arch}.deb" | grep 'usr/share/man/man1/gracetop.1'
done
```

On a matching Linux host, check installation through the release installer (`sh gracetop-installer.sh`, no sudo, binary under `~/.local/bin`), or install the appropriate `.deb`. The shell installer installs the binary; the man page is available in the archive and installed by the Debian package. Homebrew users install with `brew install jaredlyon/tap/gracetop` (`homebrew-tap` is Homebrew's repository naming convention for `jaredlyon/tap`). Confirm the tap's formula update landed.

## Publish the crate manually

After both workflows and verification pass, return to the exact tagged source checkout:

```sh
git checkout --detach "v$version"
cargo publish --dry-run --locked
cargo publish --locked
```

Confirm `https://crates.io/crates/gracetop` shows the intended version. crates.io versions cannot be overwritten; correct a bad release with a new version rather than retagging. Announcements remain a separate maintainer decision after the required real-hardware use.
