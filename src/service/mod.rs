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
}

impl ServiceManagerKind {
    pub fn from_str(value: &str) -> Result<Self> {
        match value {
            "auto" => Ok(Self::Auto),
            "systemd" => Ok(Self::Systemd),
            "launchd" => Ok(Self::Launchd),
            _ => bail!("unsupported service manager: {value}"),
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum SelectedServiceManager {
    Systemd,
    Launchd,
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
        }
    }

    pub fn enable(&self) -> Result<ExitStatus> {
        match self.selected {
            SelectedServiceManager::Systemd => Systemctl::new().enable().execute(),
            SelectedServiceManager::Launchd => launchd::enable(),
        }
    }

    pub fn start(&self) -> Result<ExitStatus> {
        match self.selected {
            SelectedServiceManager::Systemd => Systemctl::new().start().execute(),
            SelectedServiceManager::Launchd => launchd::start(),
        }
    }

    pub fn stop(&self) -> Result<ExitStatus> {
        match self.selected {
            SelectedServiceManager::Systemd => Systemctl::new().stop().execute(),
            SelectedServiceManager::Launchd => launchd::stop(),
        }
    }

    pub fn restart(&self) -> Result<ExitStatus> {
        match self.selected {
            SelectedServiceManager::Systemd => Systemctl::new().restart().execute(),
            SelectedServiceManager::Launchd => launchd::restart(),
        }
    }

    pub fn status(&self) -> Result<ExitStatus> {
        match self.selected {
            SelectedServiceManager::Systemd => Systemctl::new().status().execute(),
            SelectedServiceManager::Launchd => launchd::status(),
        }
    }

    pub fn disable(&self) -> Result<ExitStatus> {
        match self.selected {
            SelectedServiceManager::Systemd => Systemctl::new().disable().execute(),
            SelectedServiceManager::Launchd => launchd::disable(),
        }
    }

    pub fn is_active(&self) -> bool {
        match self.selected {
            SelectedServiceManager::Systemd => Systemctl::new().is_active(),
            SelectedServiceManager::Launchd => launchd::is_active(),
        }
    }

    pub fn is_enabled(&self) -> bool {
        match self.selected {
            SelectedServiceManager::Systemd => Systemctl::new().is_enabled(),
            SelectedServiceManager::Launchd => launchd::is_loaded(),
        }
    }

    pub fn daemon_reload(&self) -> Result<ExitStatus> {
        match self.selected {
            SelectedServiceManager::Systemd => Systemctl::new().daemon_reload().execute(),
            SelectedServiceManager::Launchd => Ok(std::process::Command::new("true").status()?),
        }
    }

    pub fn reset_failed(&self) -> Result<ExitStatus> {
        match self.selected {
            SelectedServiceManager::Systemd => Systemctl::new().reset_failed().execute(),
            SelectedServiceManager::Launchd => Ok(std::process::Command::new("true").status()?),
        }
    }

    pub fn logs(&self) -> Result<ExitStatus> {
        match self.selected {
            SelectedServiceManager::Systemd => systemd::journalctl_logs(),
            SelectedServiceManager::Launchd => launchd::logs(),
        }
    }
}

fn select_service_manager(kind: ServiceManagerKind, os: &str) -> Result<SelectedServiceManager> {
    match kind {
        ServiceManagerKind::Systemd => Ok(SelectedServiceManager::Systemd),
        ServiceManagerKind::Launchd => Ok(SelectedServiceManager::Launchd),
        ServiceManagerKind::Auto => match os {
            "linux" => Ok(SelectedServiceManager::Systemd),
            "macos" => Ok(SelectedServiceManager::Launchd),
            // Windows daemon support is wired up in a follow-up change.
            "windows" => bail!("Windows daemon management is not supported yet"),
            _ => bail!("unsupported operating system for auto service manager: {os}"),
        },
    }
}

/// Renders the service definition content for the given parameters
pub fn render_service_definition(binary_path: &str, config_root: &str) -> String {
    match std::env::consts::OS {
        "macos" => launchd::build_plist(binary_path, config_root),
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
    fn test_select_explicit_launchd_succeeds() {
        let result = ServiceManager::new(ServiceManagerKind::Launchd);
        assert!(result.is_ok());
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
}
