use crate::cmd::{CronCommands, ProxyCommands};
use crate::config::{Config, apply_mihomo_override, parse_config};
#[cfg(unix)]
use crate::cron;
#[cfg(unix)]
use crate::proxy::{proxy_export_cmd, proxy_unset_cmd};
use crate::resolve_mihomo_bin;
use crate::service::{ServiceManager, render_service_definition, ServiceManagerKind, resolve_service_path};
use crate::ui::{install_ui, resolve_external_ui_path};
use crate::utils::create_parent_dir;
use crate::utils::{
    DETAIL_PREFIX, copy_mihomo, delete_file, download_file, try_decode_base64_file_inplace,
};

use anyhow::Error;

use std::fs;
#[cfg(unix)]
use std::os::unix::prelude::PermissionsExt;
use std::path::{Path, PathBuf};
use std::process::Command;

use anyhow::{Result, anyhow, bail};
use colored::Colorize;
#[cfg(unix)]
use local_ip_address::local_ip;
use reqwest::Client;
use shellexpand::tilde;
use tempfile::NamedTempFile;

#[derive(Debug)]
pub struct Mihoro {
    // global mihoro config
    pub prefix: String,
    pub config: Config,

    // mihomo global variables derived from mihoro config
    pub mihomo_target_binary_path: String,
    pub mihomo_target_config_root: String,
    pub mihomo_target_config_path: String,
    pub mihomo_service_name: String,
    pub mihomo_target_service_path: String,
}

/// Outcome of a single setup stage, used by `mihoro init`.
pub enum StageStatus {
    Installed,
    Skipped(String),
    Failed(Error),
}

/// Plan returned by [`Mihoro::prepare_binary`]: either we already have the binary and
/// nothing needs swapping, or we downloaded a new one to a temp file that the install
/// step must consume.
///
/// The split exists so the network-killing `Systemctl::stop` happens only after every
/// other download stage has finished - otherwise the still-running mihomo proxy gets
/// torn down mid-init and subsequent reqwest calls hit `Connection refused` against
/// the configured `https_proxy`.
pub enum BinaryPlan {
    Skip(String),
    Install(NamedTempFile),
}

impl Mihoro {
    pub fn new(config_path: &str) -> Result<Mihoro> {
        let config = parse_config(tilde(config_path).as_ref())?;
        Ok(Self::from_config(config))
    }

    /// Build a `Mihoro` from an already-validated `Config`.
    pub fn from_config(config: Config) -> Mihoro {
        let service_name = normalize_service_name(&config.service_name);
        Mihoro {
            prefix: String::from("mihoro:"),
            mihomo_target_binary_path: tilde(&config.mihomo_binary_path).to_string(),
            mihomo_target_config_root: tilde(&config.mihomo_config_root).to_string(),
            mihomo_target_config_path: tilde(&format!("{}/config.yaml", config.mihomo_config_root))
                .to_string(),
            mihomo_service_name: service_name.clone(),
            mihomo_target_service_path: resolve_service_path(&config, &service_name),
            config,
        }
    }

    pub fn service_manager(&self) -> Result<ServiceManager> {
        let kind_str = self.config.service_manager.as_deref().unwrap_or("auto");
        let kind = ServiceManagerKind::from_str(kind_str)?;
        ServiceManager::new(kind)
    }

    /// Stage 1 of the binary install: resolve the URL and download to a temp file.
    ///
    /// Skips if the binary exists and `force` is false. The returned [`BinaryPlan`] is
    /// handed to [`Mihoro::install_binary`] *after* every other download stage so that
    /// stopping the running mihomo service does not break the user's `https_proxy`
    /// while we still need to reach the network.
    pub async fn prepare_binary(
        &self,
        client: &Client,
        force: bool,
        arch_override: Option<&str>,
    ) -> Result<BinaryPlan> {
        let binary_exists = fs::metadata(&self.mihomo_target_binary_path).is_ok();
        if binary_exists && !force {
            return Ok(BinaryPlan::Skip(format!(
                "binary exists at {}",
                self.mihomo_target_binary_path
            )));
        }
        let binary_url = resolve_mihomo_bin::resolve_binary_url(
            client,
            &self.config,
            arch_override,
            DETAIL_PREFIX,
        )
        .await?;

        let temp_file = NamedTempFile::new()?;
        download_file(
            client,
            &binary_url,
            temp_file.path(),
            &self.config.mihoro_user_agent,
        )
        .await?;
        Ok(BinaryPlan::Install(temp_file))
    }

    /// Stage 2 of the binary install: stop the running service if any, then extract the
    /// downloaded binary into place and set its executable bit.
    ///
    /// Must run *after* every other network-dependent stage; see [`BinaryPlan`].
    pub async fn install_binary(&self, temp_file: NamedTempFile) -> Result<StageStatus> {
        // Stop mihomo.service before overwriting to avoid "Text file busy".
        let binary_exists = fs::metadata(&self.mihomo_target_binary_path).is_ok();
        if binary_exists {
            println!(
                "{} Stopping service before overwriting binary...",
                DETAIL_PREFIX.cyan()
            );
            self.service_manager()?.stop(&self.mihomo_service_name)?;
        }

        copy_mihomo(
            temp_file.path(),
            &self.mihomo_target_binary_path,
            DETAIL_PREFIX.cyan(),
        )?;
        #[cfg(unix)]
        {
            let executable = fs::Permissions::from_mode(0o755);
            fs::set_permissions(&self.mihomo_target_binary_path, executable)?;
        }
        Ok(StageStatus::Installed)
    }

    /// Download remote config YAML and apply TOML overrides.
    /// If the config file already exists and `force` is false, only re-applies overrides.
    pub async fn ensure_remote_config(&self, client: &Client, force: bool) -> Result<StageStatus> {
        let config_path = Path::new(&self.mihomo_target_config_path);
        if !force && config_path.exists() {
            // Re-apply TOML overrides onto the cached YAML so user changes take effect.
            let changed =
                apply_mihomo_override(&self.mihomo_target_config_path, &self.config.mihomo_config)?;
            return if changed {
                Ok(StageStatus::Installed)
            } else {
                Ok(StageStatus::Skipped("config already current".to_string()))
            };
        }

        download_file(
            client,
            &self.config.remote_config_url,
            config_path,
            &self.config.mihoro_user_agent,
        )
        .await?;
        try_decode_base64_file_inplace(&self.mihomo_target_config_path)?;
        apply_mihomo_override(&self.mihomo_target_config_path, &self.config.mihomo_config)?;
        Ok(StageStatus::Installed)
    }

    /// Download geodata.  Skips files that already exist (unless `force`).
    pub async fn ensure_geodata(&self, client: &Client, force: bool) -> Result<StageStatus> {
        let Some(ref geox_url) = self.config.mihomo_config.geox_url else {
            return Ok(StageStatus::Skipped("geox_url not configured".to_string()));
        };

        let geodata_mode = self.config.mihomo_config.geodata_mode.unwrap_or(false);
        let config_root = Path::new(&self.mihomo_target_config_root);

        if geodata_mode {
            let geoip_path = config_root.join("geoip.dat");
            let geosite_path = config_root.join("geosite.dat");
            if !force && geoip_path.exists() && geosite_path.exists() {
                return Ok(StageStatus::Skipped("geodata present".to_string()));
            }
            if force || !geoip_path.exists() {
                download_file(
                    client,
                    &geox_url.geoip,
                    &geoip_path,
                    &self.config.mihoro_user_agent,
                )
                .await?;
            }
            if force || !geosite_path.exists() {
                download_file(
                    client,
                    &geox_url.geosite,
                    &geosite_path,
                    &self.config.mihoro_user_agent,
                )
                .await?;
            }
        } else {
            let mmdb_path = config_root.join("country.mmdb");
            if !force && mmdb_path.exists() {
                return Ok(StageStatus::Skipped("geodata present".to_string()));
            }
            download_file(
                client,
                &geox_url.mmdb,
                &mmdb_path,
                &self.config.mihoro_user_agent,
            )
            .await?;
        }

        Ok(StageStatus::Installed)
    }

    /// Install the web dashboard.  Skips if the target directory already has an `index.html`
    /// (unless `force`).
    pub async fn ensure_ui(&self, client: &Client, force: bool) -> Result<StageStatus> {
        let Some(ui) = self.config.ui.as_ref() else {
            return Ok(StageStatus::Skipped("UI management disabled".to_string()));
        };
        let Some(target_dir) = self.external_ui_target_dir() else {
            return Ok(StageStatus::Skipped("`external_ui` path unset".to_string()));
        };
        if !force && target_dir.join("index.html").exists() {
            return Ok(StageStatus::Skipped(format!(
                "{} already installed",
                ui.as_config_value()
            )));
        }
        install_ui(
            client,
            ui,
            &target_dir,
            &self.config.mihoro_user_agent,
            DETAIL_PREFIX.cyan(),
        )
        .await?;
        Ok(StageStatus::Installed)
    }

    /// Write the service definition file: the systemd unit, the launchd
    /// plist, or the Windows daemon definition.  Skips if the file already
    /// exists with identical rendered content.
    ///
    /// On Windows the "service definition" comes with the constant Run-key
    /// autostart entry that triggers `mihorod serve` (see the daemon module
    /// docs).
    pub async fn ensure_service(&self) -> Result<StageStatus> {
        // Validate the configured service manager selection before registering
        // anything: an explicit manager that cannot work on this platform must
        // fail here rather than half-register a service definition (or a
        // daemon autostart entry) that later operations dispatch away from.
        self.service_manager()?;

        // Windows registration preconditions: the daemon binary must sit next
        // to mihoro, and the singular daemon definition must be unclaimed.
        #[cfg(windows)]
        let mihorod = crate::daemon::mihorod_path()?;
        #[cfg(windows)]
        {
            if !mihorod.exists() {
                bail!(
                    "mihorod daemon not found at {} - reinstall mihoro so `mihorod.exe` sits next to `mihoro.exe`",
                    mihorod.display()
                );
            }
            // Single registration: the daemon definition is singular, so a
            // second mihoro registration under a different name would
            // silently fight over it.
            let registered = crate::daemon::registered_mihorod_services()?;
            crate::daemon::ensure_single_registration(&self.mihomo_service_name, &registered)?;
        }

        // On Windows the daemon resolves paths itself at logon, from a working
        // directory that differs from the init shell's, so supervision paths
        // are persisted absolute; on Unix the tilde-expanded forms are
        // rendered as configured.
        #[cfg(windows)]
        let (binary_path, config_root) = (
            resolve_supervision_path(&self.mihomo_target_binary_path)?,
            resolve_supervision_path(&self.mihomo_target_config_root)?,
        );
        #[cfg(unix)]
        let (binary_path, config_root) = (
            self.mihomo_target_binary_path.as_str(),
            self.mihomo_target_config_root.as_str(),
        );

        let service_content =
            render_service_definition(&self.mihomo_service_name, &binary_path, &config_root);

        // A missing, unreadable, or differently rendered file is (re)written;
        // only identical rendered content counts as unchanged.
        let definition_unchanged = fs::read_to_string(&self.mihomo_target_service_path)
            .is_ok_and(|existing| existing == service_content);
        if !definition_unchanged {
            create_parent_dir(Path::new(&self.mihomo_target_service_path))?;
            fs::write(&self.mihomo_target_service_path, &service_content)?;
        }

        #[cfg(unix)]
        {
            if definition_unchanged {
                return Ok(StageStatus::Skipped("service file unchanged".to_string()));
            }
            self.service_manager()?.daemon_reload()?;
            println!(
                "{} Created service at {}",
                DETAIL_PREFIX.cyan(),
                self.mihomo_target_service_path.underline().yellow()
            );
        }

        // The Run-key trigger is a constant (`mihorod serve`); it is ensured
        // even when the definition is unchanged, e.g. when the user removed
        // the entry.
        #[cfg(windows)]
        {
            let command = crate::daemon::autostart_command(&mihorod);
            let entry_changed = if crate::daemon::autostart_value(&self.mihomo_service_name)
                .as_deref()
                != Some(&command)
            {
                crate::daemon::enable_autostart(&self.mihomo_service_name, &command)?;
                true
            } else {
                false
            };

            if definition_unchanged && !entry_changed {
                return Ok(StageStatus::Skipped(
                    "daemon registration unchanged".to_string(),
                ));
            }
            if !definition_unchanged {
                println!(
                    "{} Rendered daemon definition at {}",
                    DETAIL_PREFIX.cyan(),
                    self.mihomo_target_service_path.underline().yellow()
                );
            }
            if entry_changed {
                println!(
                    "{} Registered autostart entry for {}",
                    DETAIL_PREFIX.cyan(),
                    mihorod.display().to_string().underline().yellow()
                );
            }
        }

        Ok(StageStatus::Installed)
    }

    /// Enable and start mihomo.service, ensuring both autostart and current-session state.
    ///
    /// Always enables mihomo.service so it survives reboots, even if it was already running but
    /// not enabled (e.g. started manually after a previous failed init).
    pub async fn ensure_service_running(&self) -> Result<StageStatus> {
        let service_manager = self.service_manager()?;
        let is_active = service_manager.is_active(&self.mihomo_service_name);
        let is_enabled = service_manager.is_enabled(&self.mihomo_service_name);

        if is_active && is_enabled {
            return Ok(StageStatus::Skipped(
                "already running and enabled".to_string(),
            ));
        }

        if !is_enabled {
            service_manager.enable(&self.mihomo_service_name)?;
        }
        if !is_active {
            service_manager.start(&self.mihomo_service_name)?;
        }
        Ok(StageStatus::Installed)
    }

    pub async fn update_core(
        &self,
        client: &Client,
        arch_override: Option<&str>,
    ) -> Result<StageStatus> {
        // Check if binary exists
        let binary_exists = fs::metadata(&self.mihomo_target_binary_path).is_ok();
        if !binary_exists {
            return Err(anyhow!(
                "Mihomo binary not found at {}. Run `mihoro init` first.",
                self.mihomo_target_binary_path
            ));
        }

        // Resolve binary URL (auto-detect from GitHub or use configured URL)
        let resolved_binary =
            resolve_mihomo_bin::resolve_binary(client, &self.config, arch_override, DETAIL_PREFIX)
                .await?;
        if let Some(latest_version) = resolved_binary.version.as_deref() {
            match installed_mihomo_version(&self.mihomo_target_binary_path) {
                Ok(Some(installed_version)) if installed_version == latest_version => {
                    println!(
                        "{} Mihomo core is already up to date ({})",
                        DETAIL_PREFIX.green(),
                        installed_version.bold()
                    );
                    return Ok(StageStatus::Skipped(format!(
                        "already at {}",
                        installed_version
                    )));
                }
                Ok(Some(installed_version)) => {
                    println!(
                        "{} Updating mihomo core: {} -> {}",
                        DETAIL_PREFIX.cyan(),
                        installed_version.bold(),
                        latest_version.bold()
                    );
                }
                Ok(None) => {
                    println!(
                        "{} Could not detect installed mihomo version; downloading latest ({})",
                        DETAIL_PREFIX.yellow(),
                        latest_version.bold()
                    );
                }
                Err(err) => {
                    println!(
                        "{} Could not check installed mihomo version: {:#}",
                        DETAIL_PREFIX.yellow(),
                        err
                    );
                    println!(
                        "{} Downloading latest mihomo core ({})",
                        DETAIL_PREFIX.cyan(),
                        latest_version.bold()
                    );
                }
            }
        }

        // Create a temporary file for downloading
        let temp_file = NamedTempFile::new()?;
        let temp_path = temp_file.path();

        // Download mihomo binary first (before stopping service)
        download_file(
            client,
            &resolved_binary.url,
            temp_path,
            &self.config.mihoro_user_agent,
        )
        .await?;

        // Stop mihomo.service before overwriting binary to avoid "Text file busy" error
        println!(
            "{} Stopping {} before overwriting...",
            DETAIL_PREFIX.yellow(),
            self.mihomo_service_name
        );
        self.service_manager()?.stop(&self.mihomo_service_name)?;

        // Extract and overwrite the binary
        copy_mihomo(
            temp_path,
            &self.mihomo_target_binary_path,
            DETAIL_PREFIX.cyan(),
        )?;

        // Set executable permission
        #[cfg(unix)]
        {
            let executable = fs::Permissions::from_mode(0o755);
            fs::set_permissions(&self.mihomo_target_binary_path, executable)?;
        }

        Ok(StageStatus::Installed)
    }

    pub async fn update_config(&self, client: &Client) -> Result<StageStatus> {
        // Download remote mihomo config and apply override
        download_file(
            client,
            &self.config.remote_config_url,
            Path::new(&self.mihomo_target_config_path),
            &self.config.mihoro_user_agent,
        )
        .await?;

        // Try to decode base64 file in place if file is base64 encoding, otherwise do nothing
        try_decode_base64_file_inplace(&self.mihomo_target_config_path)?;

        apply_mihomo_override(&self.mihomo_target_config_path, &self.config.mihomo_config)?;
        println!(
            "{} Updated and applied config overrides",
            DETAIL_PREFIX.cyan()
        );
        Ok(StageStatus::Installed)
    }

    pub async fn update_geodata(&self, client: &Client) -> Result<StageStatus> {
        if let Some(geox_url) = self.config.mihomo_config.geox_url.clone() {
            // Download geodata files based on `geodata_mode`
            let geodata_mode = self.config.mihomo_config.geodata_mode.unwrap_or(false);
            if geodata_mode {
                download_file(
                    client,
                    &geox_url.geoip,
                    &Path::new(&self.mihomo_target_config_root).join("geoip.dat"),
                    &self.config.mihoro_user_agent,
                )
                .await?;
                download_file(
                    client,
                    &geox_url.geosite,
                    &Path::new(&self.mihomo_target_config_root).join("geosite.dat"),
                    &self.config.mihoro_user_agent,
                )
                .await?;
            } else {
                download_file(
                    client,
                    &geox_url.mmdb,
                    &Path::new(&self.mihomo_target_config_root).join("country.mmdb"),
                    &self.config.mihoro_user_agent,
                )
                .await?;
            }

            println!("{} Downloaded and updated geodata", DETAIL_PREFIX.cyan());
        } else {
            return Ok(StageStatus::Skipped("`geox_url` undefined".to_string()));
        }
        Ok(StageStatus::Installed)
    }

    pub async fn update_ui(&self, client: &Client) -> Result<StageStatus> {
        let Some(ui) = self.config.ui.as_ref() else {
            return Ok(StageStatus::Skipped("UI management disabled".to_string()));
        };

        let Some(target_dir) = self.external_ui_target_dir() else {
            return Ok(StageStatus::Skipped("`external_ui` undefined".to_string()));
        };

        install_ui(
            client,
            ui,
            &target_dir,
            &self.config.mihoro_user_agent,
            DETAIL_PREFIX.cyan(),
        )
        .await?;
        Ok(StageStatus::Installed)
    }

    pub async fn restart_service(&self) -> Result<StageStatus> {
        println!(
            "{} Restarting {}...",
            DETAIL_PREFIX.cyan(),
            self.mihomo_service_name
        );
        self.service_manager()?.restart(&self.mihomo_service_name)?;
        Ok(StageStatus::Installed)
    }

    pub async fn apply(&self) -> Result<()> {
        // Apply mihomo config override
        apply_mihomo_override(&self.mihomo_target_config_path, &self.config.mihomo_config).map(
            |_| {
                println!(
                    "{} Applied mihomo config overrides",
                    self.prefix.green().bold()
                );
            },
        )?;

        // Restart service
        self.service_manager()?
            .restart(&self.mihomo_service_name)
            .map(|_| {
                println!(
                    "{} Restarted {}",
                    self.prefix.green().bold(),
                    self.mihomo_service_name
                );
            })?;
        Ok(())
    }

    pub fn uninstall(&self) -> Result<()> {
        // Ownership before anything destructive: the definition - and the
        // daemon behind it - are singular while Run-key entries are per name.
        // Uninstalling a config that does not own the definition must neither
        // delete it nor stop its daemon.
        #[cfg(windows)]
        if let Some(definition) = crate::daemon::try_read_definition() {
            crate::daemon::ensure_definition_matches(&definition, &self.mihomo_service_name)?;
        }

        let service_manager = self.service_manager()?;
        service_manager.stop(&self.mihomo_service_name)?;
        service_manager.disable(&self.mihomo_service_name)?;

        // Remove the service definition: the unit file on Unix, the rendered
        // daemon definition on Windows (the Run-key entry was removed by
        // `disable` above).
        delete_file(&self.mihomo_target_service_path, self.prefix.cyan())?;
        delete_file(&self.mihomo_target_config_path, self.prefix.cyan())?;

        service_manager.daemon_reload()?;
        service_manager.reset_failed()?;
        println!(
            "{} Disabled and reloaded service manager state",
            self.prefix.green().bold()
        );

        // Disable and remove cron job
        #[cfg(unix)]
        cron::disable_auto_update(&self.prefix)?;

        println!(
            "{} You may need to remove mihomo binary and config directory manually",
            self.prefix.yellow()
        );

        let remove_cmd = if cfg!(windows) {
            // `Remove-Item` binds multiple paths via a comma-separated array;
            // quote the paths so spaces do not split them.
            format!(
                "Remove-Item -Recurse -LiteralPath '{}', '{}'",
                self.mihomo_target_binary_path, self.mihomo_target_config_root
            )
        } else {
            format!(
                "rm -R '{}' '{}'",
                self.mihomo_target_binary_path, self.mihomo_target_config_root
            )
        };
        println!("{} `{}`", "->".dimmed(), remove_cmd.underline().bold());
        Ok(())
    }

    pub fn proxy_commands(&self, proxy: &Option<ProxyCommands>) -> Result<()> {
        // Proxy env export is a Unix-only helper for POSIX shells; the Windows
        // analog (system proxy settings) is designed separately.
        #[cfg(windows)]
        {
            let _ = proxy;
            bail!("`proxy` commands are not supported on Windows yet");
        }
        #[cfg(unix)]
        {
            // `mixed_port` takes precedence over `port` and `socks_port` for proxy export
            let port = self
                .config
                .mihomo_config
                .mixed_port
                .as_ref()
                .unwrap_or(&self.config.mihomo_config.port);
            let socks_port = self
                .config
                .mihomo_config
                .mixed_port
                .as_ref()
                .unwrap_or(&self.config.mihomo_config.socks_port);

            match proxy {
                Some(ProxyCommands::Export) => {
                    println!("{}", proxy_export_cmd("127.0.0.1", port, socks_port))
                }
                Some(ProxyCommands::ExportLan) => {
                    if !self.config.mihomo_config.allow_lan.unwrap_or(false) {
                        println!(
                            "{} `{}` is false, proxy is not available for LAN",
                            "warning:".yellow(),
                            "allow_lan".bold()
                        );
                    }

                    println!(
                        "{}",
                        proxy_export_cmd(&local_ip()?.to_string(), port, socks_port)
                    );
                }
                Some(ProxyCommands::Unset) => {
                    println!("{}", proxy_unset_cmd())
                }
                _ => (),
            }
            Ok(())
        }
    }

    pub fn cron_commands(&self, command: &Option<CronCommands>) -> Result<()> {
        // Auto-update via cron is Unix-only; the Windows analog (Task Scheduler)
        // is designed separately.
        #[cfg(windows)]
        {
            let _ = command;
            bail!("cron auto-update is not supported on Windows yet");
        }
        #[cfg(unix)]
        match command {
            Some(CronCommands::Enable) => {
                cron::enable_auto_update(self.config.auto_update_interval, &self.prefix)
            }
            Some(CronCommands::Disable) => cron::disable_auto_update(&self.prefix),
            Some(CronCommands::Status) => {
                cron::get_cron_status(&self.prefix, &self.mihomo_target_config_path)
            }
            _ => Ok(()),
        }
    }

    fn external_ui_target_dir(&self) -> Option<PathBuf> {
        self.config
            .mihomo_config
            .external_ui
            .as_deref()
            .map(|external_ui| {
                resolve_external_ui_path(&self.mihomo_target_config_root, external_ui)
            })
    }
}

fn installed_mihomo_version(binary_path: &str) -> Result<Option<String>> {
    let output = Command::new(binary_path)
        .arg("-v")
        .output()
        .map_err(|err| anyhow!("failed to run `{binary_path} -v`: {err}"))?;

    if !output.status.success() {
        return Err(anyhow!(
            "`{} -v` exited with {}",
            binary_path,
            output.status
        ));
    }

    let stdout = String::from_utf8_lossy(&output.stdout);
    let stderr = String::from_utf8_lossy(&output.stderr);
    Ok(extract_mihomo_version(&format!("{stdout}\n{stderr}")))
}

fn extract_mihomo_version(output: &str) -> Option<String> {
    output
        .split_whitespace()
        .find_map(normalize_mihomo_version_token)
}

fn normalize_mihomo_version_token(token: &str) -> Option<String> {
    let token = token.trim_matches(|c: char| {
        c == ',' || c == ';' || c == ':' || c == '(' || c == ')' || c == '[' || c == ']'
    });

    let is_stable_version = token
        .strip_prefix('v')
        .and_then(|rest| rest.chars().next())
        .is_some_and(|c| c.is_ascii_digit());

    let is_bare_stable_version =
        token.chars().next().is_some_and(|c| c.is_ascii_digit()) && token.contains('.');

    if is_stable_version || token.starts_with("alpha-") {
        Some(token.to_string())
    } else if is_bare_stable_version {
        Some(format!("v{token}"))
    } else {
        None
    }
}

/// Resolve a configured supervision path to an absolute one for the daemon
/// definition.
///
/// The daemon's working directory at logon differs from the shell's, so a
/// relative path would resolve against a different directory than at init
/// time. Tilde forms are expanded (already absolute); remaining relative
/// forms - including drive-relative ones like `C:bin` - are anchored at the
/// current directory of the init invocation, the same interpretation the
/// CLI applies to `-m`.
#[cfg(windows)]
fn resolve_supervision_path(path: &str) -> Result<String> {
    let expanded = tilde(path).to_string();
    let absolute = std::path::absolute(&expanded)?;
    Ok(absolute
        .components()
        .collect::<PathBuf>()
        .to_string_lossy()
        .to_string())
}

fn normalize_service_name(service_name: &str) -> String {
    // Windows daemon registrations (Run key value names) carry no suffix.
    if cfg!(windows) {
        service_name
            .strip_suffix(".service")
            .unwrap_or(service_name)
            .to_string()
    } else if service_name.ends_with(".service") {
        service_name.to_string()
    } else {
        format!("{service_name}.service")
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;
    use tempfile::tempdir;

    use crate::service::*;

    #[test]
    #[cfg(windows)]
    fn test_resolve_supervision_path_yields_absolute_paths() {
        // Already-absolute paths pass through unchanged.
        let absolute = if cfg!(windows) {
            r"C:\bin\mihomo.exe"
        } else {
            "/bin/mihomo"
        };
        assert_eq!(resolve_supervision_path(absolute).unwrap(), absolute);

        // Tilde forms resolve to the home directory.
        let resolved = resolve_supervision_path("~/.local/bin/mihomo").unwrap();
        assert!(Path::new(&resolved).is_absolute());
        assert!(!resolved.starts_with('~'));

        // Relative forms are anchored at the current directory.
        let resolved = resolve_supervision_path("./bin/mihomo.exe").unwrap();
        assert!(Path::new(&resolved).is_absolute());

        // Drive-relative forms resolve against the drive's current directory.
        #[cfg(windows)]
        {
            let resolved = resolve_supervision_path("C:bin\\mihomo.exe").unwrap();
            assert!(Path::new(&resolved).is_absolute());
            assert!(resolved.starts_with("C:"));
        }
    }

    /// Test that Mihoro::new correctly parses config and derives paths
    #[test]
    fn test_mihoro_new_parses_config_and_derives_paths() -> Result<()> {
        let dir = tempdir()?;
        let config_path = dir.path().join("test.toml");

        // Write a valid config file
        let toml_content = r#"
            remote_config_url = "http://example.com/config.yaml"
            mihomo_binary_path = "/tmp/test/mihomo"
            mihomo_config_root = "/tmp/test/mihomo"
            user_systemd_root = "/tmp/test/systemd"
        "#;
        fs::write(&config_path, toml_content)?;

        let mihoro = Mihoro::new(&config_path.to_str().unwrap().to_string())?;

        assert_eq!(mihoro.mihomo_target_binary_path, "/tmp/test/mihomo");
        assert_eq!(mihoro.mihomo_target_config_root, "/tmp/test/mihomo");
        assert_eq!(
            mihoro.mihomo_target_config_path,
            "/tmp/test/mihomo/config.yaml"
        );
        if std::env::consts::OS == "macos" {
            assert!(
                mihoro
                    .mihomo_target_service_path
                    .ends_with("/Library/LaunchAgents/mihomo.plist")
            );
        } else {
            // On Windows the service definition is the rendered daemon
            // definition in the daemon state directory.
            #[cfg(windows)]
            assert_eq!(
                mihoro.mihomo_target_service_path,
                crate::daemon::definition_path()
                    .to_string_lossy()
                    .to_string()
            );
            #[cfg(unix)]
            assert_eq!(
                mihoro.mihomo_target_service_path,
                "/tmp/test/systemd/mihomo.service"
            );
        }
        let expected_service_name = if cfg!(windows) {
            "mihomo"
        } else {
            "mihomo.service"
        };
        assert_eq!(mihoro.mihomo_service_name, expected_service_name);

        Ok(())
    }

    /// Test that proxy_commands uses mixed_port when set
    #[test]
    #[cfg(unix)]
    fn test_proxy_commands_uses_mixed_port_when_set() -> Result<()> {
        let dir = tempdir()?;
        let config_path = dir.path().join("test.toml");

        let toml_content = r#"
            remote_config_url = "http://example.com/config.yaml"
            mihomo_binary_path = "/tmp/test/mihomo"
            mihomo_config_root = "/tmp/test/mihomo"
            user_systemd_root = "/tmp/test/systemd"

            [mihomo_config]
            port = 7891
            socks_port = 7892
            mixed_port = 7890
        "#;
        fs::write(&config_path, toml_content)?;

        let mihoro = Mihoro::new(&config_path.to_str().unwrap().to_string())?;

        // Test Export command (should use mixed_port 7890)
        let cmd = mihoro.proxy_commands(&Some(ProxyCommands::Export));
        assert!(cmd.is_ok());

        Ok(())
    }

    /// Test that proxy_commands falls back to port/socks_port when mixed_port is None
    #[test]
    #[cfg(unix)]
    fn test_proxy_commands_fallback_to_port_when_mixed_port_none() -> Result<()> {
        let dir = tempdir()?;
        let config_path = dir.path().join("test.toml");

        let toml_content = r#"
            remote_config_url = "http://example.com/config.yaml"
            mihomo_binary_path = "/tmp/test/mihomo"
            mihomo_config_root = "/tmp/test/mihomo"
            user_systemd_root = "/tmp/test/systemd"

            [mihomo_config]
            port = 7891
            socks_port = 7892
        "#;
        fs::write(&config_path, toml_content)?;

        let mihoro = Mihoro::new(&config_path.to_str().unwrap().to_string())?;

        let cmd = mihoro.proxy_commands(&Some(ProxyCommands::Export));
        assert!(cmd.is_ok());

        Ok(())
    }

    #[test]
    fn test_external_ui_target_dir_resolves_relative_path() -> Result<()> {
        let dir = tempdir()?;
        let config_path = dir.path().join("test.toml");

        let toml_content = r#"
            remote_config_url = "http://example.com/config.yaml"
            mihomo_binary_path = "/tmp/test/mihomo"
            mihomo_config_root = "/tmp/test/mihomo"
            user_systemd_root = "/tmp/test/systemd"

            [mihomo_config]
            external_ui = "ui"
        "#;
        fs::write(&config_path, toml_content)?;

        let mihoro = Mihoro::new(&config_path.to_str().unwrap().to_string())?;
        assert_eq!(
            mihoro.external_ui_target_dir(),
            Some(PathBuf::from("/tmp/test/mihomo/ui"))
        );

        Ok(())
    }

    #[test]
    fn test_extract_mihomo_version_from_stable_output() {
        let output = "Mihomo Meta v1.19.23 linux amd64 with go1.25.1 2026-04-07";
        assert_eq!(extract_mihomo_version(output), Some("v1.19.23".to_string()));
    }

    #[test]
    fn test_extract_mihomo_version_normalizes_bare_stable_output() {
        let output = "Mihomo Meta 1.19.23 linux amd64 with go1.25.1 2026-04-07";
        assert_eq!(extract_mihomo_version(output), Some("v1.19.23".to_string()));
    }

    #[test]
    fn test_extract_mihomo_version_from_alpha_output() {
        let output = "Mihomo Meta alpha-c107c6a linux amd64 with go1.25.1";
        assert_eq!(
            extract_mihomo_version(output),
            Some("alpha-c107c6a".to_string())
        );
    }

    /// Test integration: download config → apply override → verify result
    #[test]
    fn test_integration_apply_override_flow() -> Result<()> {
        let dir = tempdir()?;
        let config_path = dir.path().join("test.toml");
        let yaml_path = dir.path().join("config.yaml");

        // Write config with custom port override
        let toml_content = r#"
            remote_config_url = "http://example.com/config.yaml"
            mihomo_binary_path = "/tmp/test/mihomo"
            mihomo_config_root = "{}"
            user_systemd_root = "/tmp/test/systemd"

            [mihomo_config]
            port = 9999
            socks_port = 9998
        "#;
        fs::write(
            &config_path,
            toml_content.replace("{}", &dir.path().to_string_lossy().replace('\\', "/")),
        )?;

        // Write initial mihomo config
        let yaml_content = r#"
            port: 8080
            socks-port: 8081
            mode: rule
            proxies:
              - name: "test"
                type: http
                server: example.com
                port: 443
        "#;
        fs::write(&yaml_path, yaml_content)?;

        // Create Mihoro instance and apply override
        let mihoro = Mihoro::new(&config_path.to_str().unwrap().to_string())?;
        apply_mihomo_override(yaml_path.to_str().unwrap(), &mihoro.config.mihomo_config)?;

        // Verify override was applied
        let updated_content = fs::read_to_string(&yaml_path)?;
        assert!(updated_content.contains("port: 9999"));
        assert!(updated_content.contains("socks-port: 9998"));
        assert!(updated_content.contains("proxies:"));

        Ok(())
    }

    #[tokio::test]
    async fn test_ensure_remote_config_skips_when_cached_config_is_current() -> Result<()> {
        let dir = tempdir()?;
        let config_path = dir.path().join("test.toml");
        let yaml_path = dir.path().join("config.yaml");

        let toml_content = r#"
            remote_config_url = "http://example.com/config.yaml"
            mihomo_binary_path = "/tmp/test/mihomo"
            mihomo_config_root = "{}"
            user_systemd_root = "/tmp/test/systemd"

            [mihomo_config]
            port = 9999
            socks_port = 9998
        "#;
        fs::write(
            &config_path,
            toml_content.replace("{}", &dir.path().to_string_lossy().replace('\\', "/")),
        )?;

        let yaml_content = r#"
            port: 8080
            socks-port: 8081
            mode: rule
            proxies:
              - name: "test"
                type: http
                server: example.com
                port: 443
        "#;
        fs::write(&yaml_path, yaml_content)?;

        let mihoro = Mihoro::new(&config_path.to_str().unwrap().to_string())?;
        apply_mihomo_override(yaml_path.to_str().unwrap(), &mihoro.config.mihomo_config)?;
        let current_content = fs::read_to_string(&yaml_path)?;

        let status = mihoro.ensure_remote_config(&Client::new(), false).await?;

        match status {
            StageStatus::Skipped(reason) => assert_eq!(reason, "config already current"),
            StageStatus::Installed => panic!("expected remote config to be skipped"),
            StageStatus::Failed(_) => panic!("ensure_remote_config returned a failed status"),
        }
        assert_eq!(fs::read_to_string(&yaml_path)?, current_content);

        Ok(())
    }

    #[test]
    fn test_create_mihomo_service_linux_contract() -> Result<()> {
        let mihomo_binary_path = "/tmp/test/mihomo";
        let mihomo_config_root = "/tmp/test/mihomo-config";

        let content = systemd::render_service_string(mihomo_binary_path, mihomo_config_root);
        assert!(content.contains("Description=mihomo Daemon, Another Clash Kernel."));
        assert!(content.contains("After=network.target NetworkManager.service"));
        assert!(content.contains("Type=simple"));
        assert!(content.contains("Restart=always"));
        assert!(content.contains(&format!(
            "ExecStart={} -d {}",
            mihomo_binary_path, mihomo_config_root
        )));
        assert!(content.contains("WantedBy=default.target"));
        Ok(())
    }

    #[test]
    #[cfg(unix)]
    fn test_create_mihomo_launchd_service_contract() -> Result<()> {
        let mihomo_binary_path = "/tmp/test/mihomo";
        let mihomo_config_root = "/tmp/test/mihomo-config";

        let content =
            launchd::build_plist("mihomo.service", mihomo_binary_path, mihomo_config_root);
        assert!(content.contains("<key>Label</key>"));
        assert!(content.contains("<string>mihomo</string>"));
        assert!(content.contains("<key>ProgramArguments</key>"));
        assert!(content.contains("<string>/bin/sh</string>"));
        assert!(content.contains("<string>-c</string>"));
        assert!(content.contains(&format!(
            "<string>{} -d {} 2>&1 | logger</string>",
            mihomo_binary_path, mihomo_config_root
        )));
        assert!(content.contains("<key>RunAtLoad</key>"));
        assert!(content.contains("<key>KeepAlive</key>"));
        Ok(())
    }

    #[test]
    fn test_normalize_service_name() {
        let expected = if cfg!(windows) {
            "mihomo"
        } else {
            "mihomo.service"
        };
        assert_eq!(normalize_service_name("mihomo"), expected);
        assert_eq!(normalize_service_name("mihomo.service"), expected);
    }
}
