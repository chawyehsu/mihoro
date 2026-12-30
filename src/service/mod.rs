/// Windows-only backend: supervision by the `mihorod` daemon instead of an
/// external service manager binary (see the module docs in [`daemon`]).
#[cfg(windows)]
pub mod daemon;
pub mod launchd;
pub mod systemd;

use std::process::ExitStatus;

use anyhow::{Result, bail};
use shellexpand::tilde;

use crate::config::Config;

use self::systemd::Systemctl;

/// Platform-neutral name of the managed service.
///
/// Development builds and tests use a distinct `mihomo-test` service so they
/// never touch a production `mihomo` registration.
#[cfg(any(test, debug_assertions))]
pub const SERVICE_NAME: &str = "mihomo-test";
/// Platform-neutral name of the managed service.
#[cfg(not(any(test, debug_assertions)))]
pub const SERVICE_NAME: &str = "mihomo";

/// systemd unit identifier of the managed service.
#[cfg(any(test, debug_assertions))]
pub const SYSTEMD_SERVICE_UNIT: &str = "mihomo-test.service";
/// systemd unit identifier of the managed service.
#[cfg(not(any(test, debug_assertions)))]
pub const SYSTEMD_SERVICE_UNIT: &str = "mihomo.service";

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
}

impl ServiceManager {
    pub fn new(kind: ServiceManagerKind) -> Result<Self> {
        let selected = select_service_manager(kind, std::env::consts::OS)?;
        Ok(Self { selected })
    }

    /// Platform-native identifier for the managed service.
    pub fn service_identifier(&self) -> &'static str {
        match self.selected {
            SelectedServiceManager::Systemd => SYSTEMD_SERVICE_UNIT,
            SelectedServiceManager::Launchd => SERVICE_NAME,
            SelectedServiceManager::Daemon => SERVICE_NAME,
        }
    }

    pub fn enable(&self) -> Result<ExitStatus> {
        match self.selected {
            SelectedServiceManager::Systemd => Systemctl::new().enable().execute(),
            SelectedServiceManager::Launchd => launchd::enable(),
            #[cfg(windows)]
            SelectedServiceManager::Daemon => daemon::ops::enable(),
            #[cfg(not(windows))]
            SelectedServiceManager::Daemon => unreachable!("daemon backend is windows-only"),
        }
    }

    pub fn start(&self) -> Result<ExitStatus> {
        match self.selected {
            SelectedServiceManager::Systemd => Systemctl::new().start().execute(),
            SelectedServiceManager::Launchd => launchd::start(),
            #[cfg(windows)]
            SelectedServiceManager::Daemon => daemon::ops::start(),
            #[cfg(not(windows))]
            SelectedServiceManager::Daemon => unreachable!("daemon backend is windows-only"),
        }
    }

    pub fn stop(&self) -> Result<ExitStatus> {
        match self.selected {
            SelectedServiceManager::Systemd => Systemctl::new().stop().execute(),
            SelectedServiceManager::Launchd => launchd::stop(),
            #[cfg(windows)]
            SelectedServiceManager::Daemon => daemon::ops::stop(),
            #[cfg(not(windows))]
            SelectedServiceManager::Daemon => unreachable!("daemon backend is windows-only"),
        }
    }

    pub fn restart(&self) -> Result<ExitStatus> {
        match self.selected {
            SelectedServiceManager::Systemd => Systemctl::new().restart().execute(),
            SelectedServiceManager::Launchd => launchd::restart(),
            #[cfg(windows)]
            SelectedServiceManager::Daemon => daemon::ops::restart(),
            #[cfg(not(windows))]
            SelectedServiceManager::Daemon => unreachable!("daemon backend is windows-only"),
        }
    }

    pub fn status(&self) -> Result<ExitStatus> {
        match self.selected {
            SelectedServiceManager::Systemd => Systemctl::new().status().execute(),
            SelectedServiceManager::Launchd => launchd::status(),
            #[cfg(windows)]
            SelectedServiceManager::Daemon => daemon::ops::status(),
            #[cfg(not(windows))]
            SelectedServiceManager::Daemon => unreachable!("daemon backend is windows-only"),
        }
    }

    pub fn disable(&self) -> Result<ExitStatus> {
        match self.selected {
            SelectedServiceManager::Systemd => Systemctl::new().disable().execute(),
            SelectedServiceManager::Launchd => launchd::disable(),
            #[cfg(windows)]
            SelectedServiceManager::Daemon => daemon::ops::disable(),
            #[cfg(not(windows))]
            SelectedServiceManager::Daemon => unreachable!("daemon backend is windows-only"),
        }
    }

    pub fn is_active(&self) -> bool {
        match self.selected {
            SelectedServiceManager::Systemd => Systemctl::new().is_active(),
            SelectedServiceManager::Launchd => launchd::is_active(),
            #[cfg(windows)]
            SelectedServiceManager::Daemon => daemon::ops::is_active(),
            #[cfg(not(windows))]
            SelectedServiceManager::Daemon => unreachable!("daemon backend is windows-only"),
        }
    }

    pub fn is_enabled(&self) -> bool {
        match self.selected {
            SelectedServiceManager::Systemd => Systemctl::new().is_enabled(),
            SelectedServiceManager::Launchd => launchd::is_loaded(),
            #[cfg(windows)]
            SelectedServiceManager::Daemon => daemon::ops::is_enabled(),
            #[cfg(not(windows))]
            SelectedServiceManager::Daemon => unreachable!("daemon backend is windows-only"),
        }
    }

    pub fn daemon_reload(&self) -> Result<ExitStatus> {
        match self.selected {
            SelectedServiceManager::Systemd => Systemctl::new().daemon_reload().execute(),
            SelectedServiceManager::Launchd => Ok(std::process::Command::new("true").status()?),
            #[cfg(windows)]
            SelectedServiceManager::Daemon => daemon::ops::noop(),
            #[cfg(not(windows))]
            SelectedServiceManager::Daemon => unreachable!("daemon backend is windows-only"),
        }
    }

    pub fn reset_failed(&self) -> Result<ExitStatus> {
        match self.selected {
            SelectedServiceManager::Systemd => Systemctl::new().reset_failed().execute(),
            SelectedServiceManager::Launchd => Ok(std::process::Command::new("true").status()?),
            #[cfg(windows)]
            SelectedServiceManager::Daemon => daemon::ops::noop(),
            #[cfg(not(windows))]
            SelectedServiceManager::Daemon => unreachable!("daemon backend is windows-only"),
        }
    }

    pub fn logs(&self) -> Result<ExitStatus> {
        match self.selected {
            SelectedServiceManager::Systemd => systemd::journalctl_logs(),
            SelectedServiceManager::Launchd => launchd::logs(),
            #[cfg(windows)]
            SelectedServiceManager::Daemon => daemon::ops::logs(),
            #[cfg(not(windows))]
            SelectedServiceManager::Daemon => unreachable!("daemon backend is windows-only"),
        }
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

/// Renders the service definition content for the given parameters: the
/// systemd unit on Linux, the launchd plist on macOS, and the daemon
/// definition TOML on Windows.
pub fn render_service_definition(binary_path: &str, config_root: &str) -> String {
    match std::env::consts::OS {
        "macos" => launchd::build_plist(binary_path, config_root),
        #[cfg(windows)]
        "windows" => daemon::render_definition(binary_path, config_root),
        _ => systemd::render_service_string(binary_path, config_root),
    }
}

pub fn resolve_service_path(config: &Config) -> String {
    match std::env::consts::OS {
        "macos" => {
            let root = config
                .service_root
                .clone()
                .unwrap_or_else(|| String::from("~/Library/LaunchAgents"));
            tilde(&format!("{}/{}.plist", root, SERVICE_NAME)).to_string()
        }
        // The rendered daemon definition in the daemon state directory is the
        // Windows service definition file; the autostart trigger lives in the
        // registry, not in a file.
        #[cfg(windows)]
        "windows" => daemon::definition_path().to_string_lossy().to_string(),
        _ => {
            let root = config
                .service_root
                .clone()
                .unwrap_or_else(|| config.user_systemd_root.clone());
            let service_file = if cfg!(windows) {
                SERVICE_NAME
            } else {
                SYSTEMD_SERVICE_UNIT
            };
            tilde(&format!("{}/{}", root, service_file)).to_string()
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

    /// Tests and dev builds must never target the production `mihomo` service.
    #[test]
    fn test_test_builds_use_distinct_service_name() {
        assert_eq!(SERVICE_NAME, "mihomo-test");
        assert_eq!(SYSTEMD_SERVICE_UNIT, "mihomo-test.service");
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
