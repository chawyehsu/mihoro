# Daemon (`mihorod`) instead of an SCM service on Windows

## Decision

Windows background operation is a **userland daemon**, not a Windows Service
Control Manager (SCM) service. `mihorod.exe` (a Windows-only, GUI-subsystem
binary) supervises the `mihomo` child — restart with backoff, rotating logs
under `~/.local/state/mihoro/logs/`, Job Object containment — starts at logon
via an unelevated HKCU `Run` key, and is controlled through mihoro's normal
verbs (`start/stop/restart/status/log`) via PID files.

## Why

- **No elevation, ever.** SCM operations all require an elevated caller;
  mihoro's Unix model (systemd user units, launchd user agents) is fully
  user-land, and Windows support preserves that.
- **Supervisor pattern ports the Unix guarantees.** SCM provides restart
  policy, log capture, and boot-start for free; a Run key provides none. By
  making mihoro itself the supervisor, `mihorod` re-implements exactly the
  pieces the Unix supervisors provide, so both platforms behave alike.
- **Two binaries** solve the console flash (GUI subsystem allocates no
  console) and the self-update lock (`mihoro.exe` self-updates freely; only
  `mihorod.exe` needs a stop-replace-start dance).

## Alternatives rejected

SCM service (elevation, machine-global); scheduled task (localized CLI output
makes state queries fragile); startup folder / VBS wrapper (COM ceremony,
AV/SmartScreen risk); single binary with self-detach (console flash,
self-update lock).

## Consequences

Accepted gaps: starts at logon only (no boot start); a dead `mihorod` stays
dead until next logon; Task Manager disable is invisible to `is_enabled`
(v1); concurrent logon sessions conflict on mihomo's ports; logoff kills the
daemon. Paths keep Unix parity (`~/.local/bin`, `~/.config/mihomo`,
`~/.local/state/mihoro`). Deferred: cron auto-update via Task Scheduler,
proxy env exports.
