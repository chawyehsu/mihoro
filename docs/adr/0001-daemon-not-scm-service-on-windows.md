# Daemon (`mihorod`) instead of an SCM service for Windows background operation

Windows background operation in mihoro is a **userland daemon**, not a Windows
Service Control Manager (SCM) service. `mihorod.exe` — a second, Windows-only
executable built with the GUI subsystem — runs as mihoro's own long-running
supervisor: it spawns the `mihomo` child, captures its stdout/stderr into
rotating log files under `~/.local/state/mihoro/logs/`, restarts the child with
backoff, and is contained with the child in a Job Object. It is launched at
logon by an unelevated HKCU `Run` key registration, and controlled through
mihoro's normal verbs (`start/stop/restart/status/log`) via a PID file.

## Why

- **No elevation, ever.** Every SCM operation (`sc create/start/stop/delete`)
  requires an elevated caller. mihoro's Unix model is fully user-land (systemd
  user units, launchd user agents), and Windows support preserves that property.
  A system-level SCM service would also introduce mihoro's first
  machine-global, per-machine-config concept.
- **The supervisor pattern ports the Unix guarantees.** SCM gives restart
  policy, log capture, and boot-start for free; a userland Run key gives none
  of them. By making mihoro itself the supervisor, `mihorod` re-implements
  exactly the pieces the Unix supervisors provide (`Restart=always` → backoff
  loop; journald/syslog → rotating log files; `ExecStartPre` sleep → in-process
  logon delay), so the two platforms behave alike without OS support.
- **Two binaries solve the console flash and the self-update lock.** A
  console-subsystem executable launched at logon shows a console window, and a
  running daemon would lock `mihoro.exe` and break self-update. Building
  `mihorod.exe` as a separate GUI-subsystem binary (Windows-only, via a
  `required-features`-gated `[[bin]]`) eliminates both: no console is ever
  allocated, and `mihoro.exe` self-updates freely while only `mihorod.exe`
  needs a stop-replace-start dance.

## Considered options

- **SCM service (`sc`/`windows-service`)** — rejected: requires elevation for
  all lifecycle operations; machine-global model conflicts with mihoro's
  per-user design.
- **Registering `mihomo.exe` directly with the SCM** — rejected for the same
  elevation reason, and it leaves no place to own logs or update logic.
- **Scheduled Task (`schtasks /SC ONLOGON`)** — rejected: localized CLI output
  makes state queries fragile; its unique advantage (logon delay) is
  replicable in-process.
- **Startup folder / VBS wrapper** — rejected: `.lnk` creation needs COM
  ceremony; VBS wrappers carry AV/SmartScreen reputation risk.
- **Single binary with self-detach** — rejected: accepts a console flash at
  logon and reintroduces the self-update file lock.

## Consequences

Accepted gaps, documented rather than engineered around: no boot-time start
(daemon starts at logon only); if `mihorod` itself dies, nothing restarts it
until next logon; disabling the entry in Task Manager is invisible to mihoro's
`is_enabled` (v1); simultaneous logon sessions conflict on mihomo's ports
(pre-existing on Unix multi-user); logoff kills the daemon.

Paths stay Unix-parity by choice: defaults remain `~/.local/bin/mihomo` and
`~/.config/mihomo` (resolved via `~` → `%USERPROFILE%`), with daemon state at
`~/.local/state/mihoro`. Deferred to later design rounds: cron auto-update
(Task Scheduler wiring) and proxy env exports.
