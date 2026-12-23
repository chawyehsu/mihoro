//! `mihorod` - mihoro's Windows background daemon.
//!
//! A separate, GUI-subsystem executable: launched at logon via an HKCU Run key
//! entry, it never allocates a console window (no flash at logon) and keeps
//! running detached while `mihoro.exe` stays a normal console CLI. All of its
//! output goes to the rotating log under `~/.local/state/mihoro/logs/`.
//!
//! Built only on Windows, and only when the `daemon_bin` feature is enabled
//! (`cargo build --features daemon_bin` / the Windows packaging pipeline).

#![cfg_attr(windows, windows_subsystem = "windows")]

fn main() {
    #[cfg(windows)]
    {
        if let Err(err) = mihoro::service::daemon::serve_main() {
            // The GUI subsystem has no console; make sure the failure is
            // visible in the daemon log (serve_main logs fatal errors itself)
            // and surface the exit code.
            eprintln!("mihorod: {err:#}");
            std::process::exit(1);
        }
    }

    #[cfg(not(windows))]
    {
        eprintln!("mihorod is only supported on Windows");
        std::process::exit(1);
    }
}
