# Releasing the standalone `deja` binary

Each release attaches standalone native Rust `deja` binaries to a GitHub release. A consumer needs
no Bun, Node, Java, or external Maestro runtime.

**A release is cut only when Sean asks.** Do not push a `v*` tag, run the release workflow, or
create a GitHub release on your own. Everything below describes the steps for when he does.

## What a release contains

| File | Platform |
| --- | --- |
| `deja-<version>-darwin-arm64` | macOS on Apple silicon (built and smoke-checked on `macos-latest`) |
| `deja-<version>-linux-x64` | Linux x86-64, `glibc >= 2.35` baseline (built and smoke-checked on `ubuntu-22.04`; the smoke test fails if the binary needs a newer glibc) |
| `SHA256SUMS` | SHA-256 checksum of each binary above |

## Cut a release (only when Sean asks)

1. Set `[workspace.package].version` in root `Cargo.toml` and merge it to `main` through a pull request.
2. Tag the merge commit. The tag must be `v` plus that version, and the tagged commit must be on
   `main`, or the workflow stops.

   ```sh
   git fetch origin && git tag v0.1.0 origin/main && git push origin v0.1.0
   ```

3. The [Release workflow](../.github/workflows/release.yml) runs on the tag push (or on manual
   dispatch with the tag name). A `resolve` job pins the tag to one commit on `main` and verifies
   `Cargo.toml`, both platform builds check out that exact SHA, run
   `deja-repo-check --require-clean --check-chart`, and build the native binaries. Each binary then
   runs [`scripts/release-smoke.sh`](../scripts/release-smoke.sh), the clean-PATH behavioral smoke
   test (see below). Only when both pass does the workflow re-verify that the tag did not move,
   compute `SHA256SUMS`, and create a **draft** GitHub release.
4. Open the draft, verify the files and `SHA256SUMS`, then publish it by hand.

The workflow runs only on a pushed `v*` tag or manual dispatch, never on pull requests or pushes to
`main`. Only the `release` job has `contents: write`.

## Release smoke test

`scripts/release-smoke.sh <binary>` runs the built binary with `env -i PATH=/usr/bin:/bin` (no
Bun, Node, Java, Maestro or Cargo) against the deterministic Web checkout fixture in
`spikes/002-web-deja`, served on `127.0.0.1` by the fixture's stdlib Python server in headless
Chromium. It checks:

- binary size (at most 60 MiB) and `--version` startup time (at most 1.5 s); `--help`; `guide`
- on Linux, that no symbol needs a glibc newer than 2.35
- `doctor --json`; `remember` (cold verify, `outcome=remembered`); `manifest check`
- a warm `run` with `outcome=passed cache=hit model_calls=0` in `deja-summary v=1`
- `list`, `inspect`, `gate` on the exact build, and `gate` refusing after the build changes

The [Release smoke workflow](../.github/workflows/release-smoke.yml) runs the same test on pull
requests that touch the release path, so the gate is proven before any tag exists.

## Build and check locally

```sh
cargo build --locked --release --bin deja
scripts/release-smoke.sh target/release/deja   # needs Chromium/Chrome and /usr/bin/python3
cargo run --locked --offline --bin deja-repo-check -- --require-clean --check-chart
```

## Pin a version and checksum (consumers)

Record the version and SHA-256 of your platform's binary in your repository from `SHA256SUMS` on
the release page:

```sh
DEJA_VERSION=0.1.0
DEJA_SHA256=<sha256 of deja-0.1.0-darwin-arm64>
```

[`docs/examples/install-deja.sh`](examples/install-deja.sh) downloads the pinned binary, verifies
the checksum before making it executable, caches it, and prints its path.
