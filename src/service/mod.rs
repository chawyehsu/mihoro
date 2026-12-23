pub mod launchd;
pub mod systemd;

use std::process::ExitStatus;

use anyhow::{Result, bail};
use shellexpand::tilde;

use crate::config::Config;

use self::systemd::Systemctl;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ServiceManagerKind {
    Auto,
    Systemd,
    Launchd,
    Daemon,
}

impl ServiceManagerKind {
    pub fn from_str(value: &str) -> Result<Self> {
        match value {
            "auto" => Ok(Self::Auto),
            "systemd" => Ok(Self::Systemd),
            "launchd" => Ok(Self::Launchd),
            "daemon" => Ok(Self::Daemon),
            _ => bail!("unsupported service manager: {value}"),
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum SelectedServiceManager {
    Systemd,
    Launchd,
    Daemon,
}

pub struct ServiceManager {
    selected: SelectedServiceManager,
    /// Path of the mihoro config file the daemon should load. Only used by the
    /// Windows daemon backend; `None` falls back to the default config path.
    config_path: Option<String>,
}

impl ServiceManager {
    pub fn new(kind: ServiceManagerKind) -> Result<Self> {
        Self::new_with_config(kind, None)
    }

    pub fn new_with_config(kind: ServiceManagerKind, config_path: Option<String>) -> Result<Self> {
        let selected = select_service_manager(kind, std::env::consts::OS)?;
        Ok(Self {
            selected,
            config_path,
        })
    }

    pub fn enable(&self, service: &str) -> Result<ExitStatus> {
        match self.selected {
            SelectedServiceManager::Systemd => Systemctl::new().enable(service).execute(),
            SelectedServiceManager::Launchd => launchd::enable(service),
            #[cfg(windows)]
            SelectedServiceManager::Daemon => {
                daemon_ops::enable(service, self.config_path.as_deref())
            }
            #[cfg(not(windows))]
            SelectedServiceManager::Daemon => unreachable!("daemon backend is windows-only"),
        }
    }

    pub fn start(&self, service: &str) -> Result<ExitStatus> {
        match self.selected {
            SelectedServiceManager::Systemd => Systemctl::new().start(service).execute(),
            SelectedServiceManager::Launchd => launchd::start(service),
            #[cfg(windows)]
            SelectedServiceManager::Daemon => daemon_ops::start(self.config_path.as_deref()),
            #[cfg(not(windows))]
            SelectedServiceManager::Daemon => unreachable!("daemon backend is windows-only"),
        }
    }

    pub fn stop(&self, service: &str) -> Result<ExitStatus> {
        match self.selected {
            SelectedServiceManager::Systemd => Systemctl::new().stop(service).execute(),
            SelectedServiceManager::Launchd => launchd::stop(service),
            #[cfg(windows)]
            SelectedServiceManager::Daemon => daemon_ops::stop(),
            #[cfg(not(windows))]
            SelectedServiceManager::Daemon => unreachable!("daemon backend is windows-only"),
        }
    }

    pub fn restart(&self, service: &str) -> Result<ExitStatus> {
        match self.selected {
            SelectedServiceManager::Systemd => Systemctl::new().restart(service).execute(),
            SelectedServiceManager::Launchd => launchd::restart(service),
            #[cfg(windows)]
            SelectedServiceManager::Daemon => daemon_ops::restart(self.config_path.as_deref()),
            #[cfg(not(windows))]
            SelectedServiceManager::Daemon => unreachable!("daemon backend is windows-only"),
        }
    }

    pub fn status(&self, service: &str) -> Result<ExitStatus> {
        match self.selected {
            SelectedServiceManager::Systemd => Systemctl::new().status(service).execute(),
            SelectedServiceManager::Launchd => launchd::status(service),
            #[cfg(windows)]
            SelectedServiceManager::Daemon => daemon_ops::status(),
            #[cfg(not(windows))]
            SelectedServiceManager::Daemon => unreachable!("daemon backend is windows-only"),
        }
    }

    pub fn disable(&self, service: &str) -> Result<ExitStatus> {
        match self.selected {
            SelectedServiceManager::Systemd => Systemctl::new().disable(service).execute(),
            SelectedServiceManager::Launchd => launchd::disable(service),
            #[cfg(windows)]
            SelectedServiceManager::Daemon => daemon_ops::disable(service),
            #[cfg(not(windows))]
            SelectedServiceManager::Daemon => unreachable!("daemon backend is windows-only"),
        }
    }

    pub fn is_active(&self, service: &str) -> bool {
        match self.selected {
            SelectedServiceManager::Systemd => Systemctl::new().is_active(service),
            SelectedServiceManager::Launchd => launchd::is_active(service),
            #[cfg(windows)]
            SelectedServiceManager::Daemon => daemon_ops::is_active(),
            #[cfg(not(windows))]
            SelectedServiceManager::Daemon => unreachable!("daemon backend is windows-only"),
        }
    }

    pub fn is_enabled(&self, service: &str) -> bool {
        match self.selected {
            SelectedServiceManager::Systemd => Systemctl::new().is_enabled(service),
            SelectedServiceManager::Launchd => launchd::is_loaded(service),
            #[cfg(windows)]
            SelectedServiceManager::Daemon => daemon_ops::is_enabled(service),
            #[cfg(not(windows))]
            SelectedServiceManager::Daemon => unreachable!("daemon backend is windows-only"),
        }
    }

    pub fn daemon_reload(&self) -> Result<ExitStatus> {
        match self.selected {
            SelectedServiceManager::Systemd => Systemctl::new().daemon_reload().execute(),
            SelectedServiceManager::Launchd => Ok(std::process::Command::new("true").status()?),
            #[cfg(windows)]
            SelectedServiceManager::Daemon => daemon_ops::noop(),
            #[cfg(not(windows))]
            SelectedServiceManager::Daemon => unreachable!("daemon backend is windows-only"),
        }
    }

    pub fn reset_failed(&self) -> Result<ExitStatus> {
        match self.selected {
            SelectedServiceManager::Systemd => Systemctl::new().reset_failed().execute(),
            SelectedServiceManager::Launchd => Ok(std::process::Command::new("true").status()?),
            #[cfg(windows)]
            SelectedServiceManager::Daemon => daemon_ops::noop(),
            #[cfg(not(windows))]
            SelectedServiceManager::Daemon => unreachable!("daemon backend is windows-only"),
        }
    }

    pub fn logs(&self, service: &str) -> Result<ExitStatus> {
        match self.selected {
            SelectedServiceManager::Systemd => systemd::journalctl_logs(service),
            SelectedServiceManager::Launchd => launchd::logs(service),
            #[cfg(windows)]
            SelectedServiceManager::Daemon => daemon_ops::logs(),
            #[cfg(not(windows))]
            SelectedServiceManager::Daemon => unreachable!("daemon backend is windows-only"),
        }
    }
}

/// Adapter between the [`ServiceManager`] operations and the Windows daemon:
/// on Windows every verb maps to a daemon control operation instead of an
/// external supervisor binary.
#[cfg(windows)]
mod daemon_ops {
    use std::os::windows::process::ExitStatusExt;
    use std::process::ExitStatus;

    use anyhow::Result;

    use crate::daemon;

    fn ok_status() -> Result<ExitStatus> {
        Ok(ExitStatus::from_raw(0))
    }

    fn resolved_config_path(config_path: Option<&str>) -> String {
        config_path
            .map(str::to_string)
            .unwrap_or_else(|| daemon::DEFAULT_CONFIG_PATH.to_string())
    }

    pub fn start(config_path: Option<&str>) -> Result<ExitStatus> {
        daemon::start(&daemon::mihorod_path()?, &resolved_config_path(config_path))?;
        ok_status()
    }

    pub fn stop() -> Result<ExitStatus> {
        daemon::stop()?;
        ok_status()
    }

    pub fn restart(config_path: Option<&str>) -> Result<ExitStatus> {
        daemon::restart(&daemon::mihorod_path()?, &resolved_config_path(config_path))?;
        ok_status()
    }

    pub fn enable(service: &str, config_path: Option<&str>) -> Result<ExitStatus> {
        let command =
            daemon::autostart_command(&daemon::mihorod_path()?, &resolved_config_path(config_path));
        daemon::enable_autostart(service, &command)?;
        ok_status()
    }

    pub fn disable(service: &str) -> Result<ExitStatus> {
        daemon::disable_autostart(service)?;
        ok_status()
    }

    pub fn status() -> Result<ExitStatus> {
        Ok(ExitStatus::from_raw(daemon::print_status()))
    }

    pub fn logs() -> Result<ExitStatus> {
        daemon::follow_log()?;
        ok_status()
    }

    pub fn is_active() -> bool {
        daemon::is_running()
    }

    pub fn is_enabled(service: &str) -> bool {
        daemon::autostart_enabled(service)
    }

    pub fn noop() -> Result<ExitStatus> {
        ok_status()
    }
}

fn select_service_manager(kind: ServiceManagerKind, os: &str) -> Result<SelectedServiceManager> {
    // An explicit manager is only valid on the platform it belongs to: a
    // parsed-but-unusable selection would otherwise invoke a foreign
    // supervisor binary at operation time or panic in an unreachable branch.
    match kind {
        ServiceManagerKind::Systemd => {
            if os != "linux" {
                bail!("the `systemd` service manager is only supported on Linux");
            }
            Ok(SelectedServiceManager::Systemd)
        }
        ServiceManagerKind::Launchd => {
            if os != "macos" {
                bail!("the `launchd` service manager is only supported on macOS");
            }
            Ok(SelectedServiceManager::Launchd)
        }
        ServiceManagerKind::Daemon => {
            if os != "windows" {
                bail!(
                    "the `daemon` service manager is only supported on Windows; \
                     use `auto`, `systemd`, or `launchd` on this platform"
                );
            }
            Ok(SelectedServiceManager::Daemon)
        }
        ServiceManagerKind::Auto => match os {
            "linux" => Ok(SelectedServiceManager::Systemd),
            "macos" => Ok(SelectedServiceManager::Launchd),
            "windows" => Ok(SelectedServiceManager::Daemon),
            _ => bail!("unsupported operating system for auto service manager: {os}"),
        },
    }
}

/// Renders the service definition content for the given parameters
pub fn render_service_definition(
    service_name: &str,
    binary_path: &str,
    config_root: &str,
) -> String {
    match std::env::consts::OS {
        "macos" => launchd::build_plist(service_name, binary_path, config_root),
        _ => systemd::render_service_string(binary_path, config_root),
    }
}

pub fn resolve_service_path(config: &Config, service_name: &str) -> String {
    match std::env::consts::OS {
        "macos" => {
            let root = config
                .service_root
                .clone()
                .unwrap_or_else(|| String::from("~/Library/LaunchAgents"));
            tilde(&format!(
                "{}/{}.plist",
                root,
                launchd::service_stem(service_name)
            ))
            .to_string()
        }
        // Windows has no service definition file; daemon coordination lives in
        // `~/.local/state/mihoro` and the autostart entry in the registry.
        "windows" => String::new(),
        _ => {
            let root = config
                .service_root
                .clone()
                .unwrap_or_else(|| config.user_systemd_root.clone());
            tilde(&format!("{}/{}", root, service_name)).to_string()
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_parse_service_manager_kind() {
        assert_eq!(
            ServiceManagerKind::from_str("auto").unwrap(),
            ServiceManagerKind::Auto
        );
        assert_eq!(
            ServiceManagerKind::from_str("systemd").unwrap(),
            ServiceManagerKind::Systemd
        );
        assert_eq!(
            ServiceManagerKind::from_str("launchd").unwrap(),
            ServiceManagerKind::Launchd
        );
        assert!(ServiceManagerKind::from_str("invalid").is_err());
    }

    #[test]
    fn test_select_explicit_launchd_on_macos() {
        let selected = select_service_manager(ServiceManagerKind::Launchd, "macos").unwrap();
        assert_eq!(selected, SelectedServiceManager::Launchd);
    }

    /// An explicit manager must be rejected on platforms it cannot drive, so
    /// no operation dispatches to a foreign supervisor binary.
    #[test]
    fn test_select_explicit_managers_are_platform_bound() {
        assert!(select_service_manager(ServiceManagerKind::Systemd, "linux").is_ok());
        assert!(select_service_manager(ServiceManagerKind::Launchd, "macos").is_ok());
        assert!(select_service_manager(ServiceManagerKind::Daemon, "windows").is_ok());

        assert!(select_service_manager(ServiceManagerKind::Systemd, "windows").is_err());
        assert!(select_service_manager(ServiceManagerKind::Systemd, "macos").is_err());
        assert!(select_service_manager(ServiceManagerKind::Launchd, "linux").is_err());
        assert!(select_service_manager(ServiceManagerKind::Launchd, "windows").is_err());
        let err = select_service_manager(ServiceManagerKind::Daemon, "linux").unwrap_err();
        assert!(err.to_string().contains("only supported on Windows"));
    }

    #[test]
    fn test_select_auto_linux() {
        let selected = select_service_manager(ServiceManagerKind::Auto, "linux").unwrap();
        assert_eq!(selected, SelectedServiceManager::Systemd);
    }

    #[test]
    fn test_select_auto_macos() {
        let selected = select_service_manager(ServiceManagerKind::Auto, "macos").unwrap();
        assert_eq!(selected, SelectedServiceManager::Launchd);
    }

    /// An explicit `daemon` service manager must be rejected with a useful
    /// error on non-Windows platforms instead of panicking in an
    /// `unreachable!` branch when an operation runs.
    #[test]
    fn test_select_daemon_rejected_on_non_windows() {
        let err = select_service_manager(ServiceManagerKind::Daemon, "linux").unwrap_err();
        assert!(err.to_string().contains("only supported on Windows"));
    }

    #[test]
    fn test_select_daemon_accepted_on_windows() {
        let selected = select_service_manager(ServiceManagerKind::Daemon, "windows").unwrap();
        assert_eq!(selected, SelectedServiceManager::Daemon);
    }
}
