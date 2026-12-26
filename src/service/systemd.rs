use std::process::{Command, ExitStatus};

use anyhow::{Context, Result};

use super::SYSTEMD_SERVICE_UNIT;

pub struct Systemctl {
    systemctl: Command,
    args: Vec<String>,
}

impl Systemctl {
    pub fn new() -> Self {
        Self {
            systemctl: Command::new("systemctl"),
            args: Vec::new(),
        }
    }

    pub fn enable(&mut self) -> &mut Self {
        self.systemctl
            .arg("--user")
            .arg("enable")
            .arg(SYSTEMD_SERVICE_UNIT);
        self.args
            .extend(["--user", "enable", SYSTEMD_SERVICE_UNIT].map(String::from));
        self
    }

    pub fn start(&mut self) -> &mut Self {
        self.systemctl
            .arg("--user")
            .arg("start")
            .arg(SYSTEMD_SERVICE_UNIT);
        self.args
            .extend(["--user", "start", SYSTEMD_SERVICE_UNIT].map(String::from));
        self
    }

    pub fn stop(&mut self) -> &mut Self {
        self.systemctl
            .arg("--user")
            .arg("stop")
            .arg(SYSTEMD_SERVICE_UNIT);
        self.args
            .extend(["--user", "stop", SYSTEMD_SERVICE_UNIT].map(String::from));
        self
    }

    pub fn restart(&mut self) -> &mut Self {
        self.systemctl
            .arg("--user")
            .arg("restart")
            .arg(SYSTEMD_SERVICE_UNIT);
        self.args
            .extend(["--user", "restart", SYSTEMD_SERVICE_UNIT].map(String::from));
        self
    }

    pub fn status(&mut self) -> &mut Self {
        self.systemctl
            .arg("--user")
            .arg("status")
            .arg(SYSTEMD_SERVICE_UNIT);
        self.args
            .extend(["--user", "status", SYSTEMD_SERVICE_UNIT].map(String::from));
        self
    }

    pub fn disable(&mut self) -> &mut Self {
        self.systemctl
            .arg("--user")
            .arg("disable")
            .arg(SYSTEMD_SERVICE_UNIT);
        self.args
            .extend(["--user", "disable", SYSTEMD_SERVICE_UNIT].map(String::from));
        self
    }

    pub fn daemon_reload(&mut self) -> &mut Self {
        self.systemctl.arg("--user").arg("daemon-reload");
        self.args
            .extend(["--user", "daemon-reload"].map(String::from));
        self
    }

    pub fn reset_failed(&mut self) -> &mut Self {
        self.systemctl.arg("--user").arg("reset-failed");
        self.args
            .extend(["--user", "reset-failed"].map(String::from));
        self
    }

    #[allow(unused)]
    pub fn command_parts(&self) -> (&str, &[String]) {
        ("systemctl", &self.args)
    }

    pub fn execute(&mut self) -> Result<ExitStatus> {
        self.systemctl
            .spawn()?
            .wait()
            .with_context(|| "failed to execute systemctl")
    }

    /// Returns `true` if the managed user service is currently active.
    pub fn is_active(&mut self) -> bool {
        self.systemctl
            .arg("--user")
            .arg("is-active")
            .arg("--quiet")
            .arg(SYSTEMD_SERVICE_UNIT)
            .status()
            .map(|s| s.success())
            .unwrap_or(false)
    }

    /// Returns `true` if the managed user service is enabled for autostart.
    pub fn is_enabled(&mut self) -> bool {
        self.systemctl
            .arg("--user")
            .arg("is-enabled")
            .arg("--quiet")
            .arg(SYSTEMD_SERVICE_UNIT)
            .status()
            .map(|s| s.success())
            .unwrap_or(false)
    }
}

/// Render the systemd unit file content for the mihomo service.
///
/// Reference: https://wiki.metacubex.one/startup/service/
pub fn render_service_string(binary_path: &str, config_root: &str) -> String {
    format!(
        "[Unit]
Description=mihomo Daemon, Another Clash Kernel.
After=network.target NetworkManager.service systemd-networkd.service iwd.service

[Service]
Type=simple
LimitNPROC=4096
LimitNOFILE=65536
Restart=always
ExecStartPre=/usr/bin/sleep 1s
ExecStart={} -d {}
ExecReload=/bin/kill -HUP $MAINPID

[Install]
WantedBy=default.target",
        binary_path, config_root
    )
}

pub fn journalctl_logs() -> Result<ExitStatus> {
    Command::new("journalctl")
        .arg("--user")
        .arg("-xeu")
        .arg(SYSTEMD_SERVICE_UNIT)
        .arg("-n")
        .arg("10")
        .arg("-f")
        .spawn()?
        .wait()
        .with_context(|| "failed to execute journalctl")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_start_command_contract() {
        let mut systemctl = Systemctl::new();
        systemctl.start();
        let (program, args) = systemctl.command_parts();
        let unit = SYSTEMD_SERVICE_UNIT;
        assert_eq!(program, "systemctl");
        assert_eq!(args, &["--user", "start", unit]);
    }

    #[test]
    fn test_status_command_contract() {
        let mut systemctl = Systemctl::new();
        systemctl.status();
        let (program, args) = systemctl.command_parts();
        let unit = SYSTEMD_SERVICE_UNIT;
        assert_eq!(program, "systemctl");
        assert_eq!(args, &["--user", "status", unit]);
    }

    #[test]
    fn test_restart_command_contract() {
        let mut systemctl = Systemctl::new();
        systemctl.restart();
        let (program, args) = systemctl.command_parts();
        let unit = SYSTEMD_SERVICE_UNIT;
        assert_eq!(program, "systemctl");
        assert_eq!(args, &["--user", "restart", unit]);
    }

    #[test]
    fn test_uninstall_related_commands_contract() {
        let mut systemctl = Systemctl::new();
        systemctl.stop().disable().daemon_reload().reset_failed();
        let (program, args) = systemctl.command_parts();
        let unit = SYSTEMD_SERVICE_UNIT;
        assert_eq!(program, "systemctl");
        assert_eq!(
            args,
            &[
                "--user",
                "stop",
                unit,
                "--user",
                "disable",
                unit,
                "--user",
                "daemon-reload",
                "--user",
                "reset-failed",
            ]
        );
    }
}
