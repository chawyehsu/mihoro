# AGENTS.md

Notes for agents working in this repo.

## Overview

Mihoro is a Rust CLI for managing Mihomo on Linux (systemd) and macOS (launchd). It installs/updates the mihomo binary, manages remote config subscriptions with local TOML overrides, and handles the per-user service, dashboard assets, cron auto-update, proxy env exports, and self-upgrade.

## Commands

```bash
cargo check --all-targets
cargo clippy
cargo fmt --all -- --check
cargo test --all-targets
cargo run -- [args]
```

CI (`.github/workflows/ci.yml`) runs the checks above.

## Structure

```
src/
├── main.rs               # CLI entry, command dispatch, stage reports
├── init.rs               # `mihoro init` bootstrap flow
├── mihoro.rs             # Core Mihoro struct: init/update/apply/uninstall
├── config.rs             # Config (TOML) + MihomoConfig, serde defaults everywhere
├── cmd.rs                # Clap derive enums
├── service/              # ServiceManager dispatcher → systemd.rs / launchd.rs
├── ui.rs                 # Dashboard source selection + asset install
├── resolve_mihomo_bin.rs # Resolve/download mihomo release artifacts
├── utils.rs              # Download with retry, gzip extraction, base64
├── proxy.rs              # Shell-specific proxy env commands
├── upgrade.rs            # Self-upgrade (feature-gated)
└── cron.rs               # Auto-update cron job management
```

## Key concepts

- **Config override**: local TOML overrides remote YAML. `MihomoYamlConfig` uses `#[serde(flatten)]` so unrecognized fields pass through; only `mihomo_config` fields are overridden.
- **Service manager**: `ServiceManager` picks systemd or launchd from the `service_manager` config (`auto` = by OS); service definitions are rendered per platform.
- **Init flow**: `mihoro init` is the onboarding path, interactive unless `--yes`. Stage reports (`StageStatus`) make reruns safe and summarize results.

## Code style

- Formatting and lint rules: see `rustfmt.toml` and `clippy.toml`
- Unit tests live alongside modules under `src/`
