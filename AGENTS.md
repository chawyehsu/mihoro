# AGENTS.md

Notes for agents working in this repo.

## Overview

Mihoro is a Rust CLI for managing Mihomo on Linux (systemd) and macOS (launchd). It installs/updates the mihomo binary, manages remote config subscriptions with local TOML overrides, and handles the per-user service, dashboard assets, cron auto-update, proxy env exports, and self-upgrade.

## Commands

Project management is via [pixi](https://pixi.sh); use pixi tasks instead of
calling `cargo` directly so the pinned toolchain (`rust-toolchain.toml`) is used:

```bash
pixi run -e dev fmt        # cargo fmt --all
pixi run -e dev lint       # cargo clippy
pixi run -e dev test       # cargo test --locked
pixi run -e dev build      # cargo build
pwsh ./build.ps1           # build + package release artifacts (out/)
```

`pixi build` (the `package` task) builds the conda package used to produce
release archives. Release/nightly artifacts are built by
`.github/workflows/build.yml` through `build.ps1`; tests, lint and coverage run
in `.github/workflows/test.yml` and `.github/workflows/coverage.yml`.

## Commits & releases

- Commit/PR titles use Conventional Commits (`feat:`, `fix:`, ...); PR titles are validated by `.github/workflows/lint-pr.yml`.
- Release PRs are managed by release-please (`release-please-config.json`, `.release-please-manifest.json`); `v*` tags trigger `.github/workflows/release.yml`, which builds archives via `build.ps1` and drafts the GitHub release.

## Structure

```
src/                       # see module comments below
├── main.rs                # CLI entry, command dispatch, stage reports
├── init.rs                # `mihoro init` bootstrap flow
├── mihoro.rs              # Core Mihoro struct: init/update/apply/uninstall
├── config.rs              # Config (TOML) + MihomoConfig, serde defaults everywhere
├── cmd.rs                 # Clap derive enums
├── service/               # ServiceManager dispatcher → systemd.rs / launchd.rs / daemon.rs
├── ui.rs                  # Dashboard source selection + asset install
├── resolve_mihomo_bin.rs  # Resolve/download mihomo release artifacts
├── utils.rs               # Download with retry, gzip extraction, base64
├── proxy.rs               # Shell-specific proxy env commands
├── upgrade.rs             # Self-upgrade (feature-gated)
└── cron.rs                # Auto-update cron job management

build.ps1                  # pixi build + packaging of release archives
pixi.toml / pixi.lock      # pixi workspace: toolchains, tasks, conda package def
scripts/env.ps1            # kache/CARGO_HOME env setup sourced by build.ps1
```

## Key concepts

- **Config override**: local TOML overrides remote YAML. `MihomoYamlConfig` uses `#[serde(flatten)]` so unrecognized fields pass through; only `mihomo_config` fields are overridden.
- **Service manager**: `ServiceManager` picks systemd or launchd from the `service_manager` config (`auto` = by OS); service definitions are rendered per platform.
- **Init flow**: `mihoro init` is the onboarding path, interactive unless `--yes`. Stage reports (`StageStatus`) make reruns safe and summarize results.

## Code style

- Formatting and lint rules: see `rustfmt.toml` and `clippy.toml`
- Unit tests live alongside modules under `src/`
