# Mihoro

Mihoro manages the mihomo proxy kernel: it installs the binary, applies remote
subscriptions with local overrides, and keeps mihomo running in the background.
This glossary fixes the vocabulary for that management model.

## Language

### Process management

**Service**:
An OS-supervised registration: mihoro writes a definition file (a systemd user
unit or a launchd agent) and the operating system's supervisor runs mihomo.
Unix only; mihoro never creates Windows SCM services or system-level services.
_Avoid_: Windows service, system service, daemon (for the Unix mechanism)

**Daemon**:
Mihoro's own long-running process (`mihorod serve`) that supervises the mihomo
child process: it captures mihomo's logs, restarts it on crash, and stops it
when told to. No OS supervisor is involved — mihorod is the supervisor. This is
the Windows mechanism.
_Avoid_: service, server, agent

**Daemon Definition**:
The rendered snapshot in the daemon state directory (`daemon.toml`) that
`mihorod` loads at startup: the service name, mihomo binary path, and config
root it supervises. It is the Windows analog of the unit file/plist; written
by `mihoro init`, changes to mihoro.toml take effect only after re-running it.
_Avoid_: daemon config (it is rendered, not edited), state file

**Autostart Entry**:
A per-user, unelevated OS registration that launches the daemon at user logon.
It is the daemon-world analog of enabling a service on Unix. It is a constant
trigger (`mihorod serve`); the supervision parameters live in the Daemon
Definition, not in the entry.
_Avoid_: service registration, startup item, scheduled task (naming a specific
mechanism before one is chosen)

**Daemon Control**:
The user-facing verbs `start`, `stop`, `restart`, `status`, `log`. They
dispatch to service operations on Unix and daemon operations on Windows;
users never need to know which underlying mechanism is in play.
_Avoid_: daemon subcommands (as user-facing wording)
