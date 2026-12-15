use anyhow::Result;
use colored::Colorize;
use self_update::cargo_crate_version;

/// Perform the upgrade to the latest version.
///
/// On Windows, `mihorod.exe` ships inside the same release asset as
/// `mihoro.exe`: the daemon is stopped before the update (its file would
/// otherwise be locked), replaced from the freshly downloaded asset, and
/// restarted afterwards if it was running. See the daemon module docs.
pub async fn run_upgrade(
    no_confirm: bool,
    target: Option<String>,
    config_path: &str,
) -> Result<()> {
    #[cfg(not(windows))]
    let _ = config_path;
    let prefix = "mihoro:";

    println!("{} Checking for mihoro updates...", prefix.cyan());

    #[cfg(windows)]
    let daemon_was_running = {
        let was_running = crate::daemon::is_running();
        if was_running {
            println!(
                "{} Stopping the mihorod daemon for the update...",
                prefix.cyan()
            );
            crate::daemon::stop()?;
        }
        was_running
    };

    let mut builder = self_update::backends::github::Update::configure();
    builder
        .repo_owner("chawyehsu")
        .repo_name("mihoro")
        .bin_name("mihoro")
        .show_download_progress(true)
        .show_output(true)
        .no_confirm(no_confirm)
        .current_version(cargo_crate_version!());

    // Override target if provided
    if let Some(target) = &target {
        builder.target(target);
    }

    let result = builder.build_async()?.update_async().await;

    match result {
        Ok(status) => {
            // Add newline to separate from self_update output
            println!();
            if status.is_updated() {
                // Replace mihorod.exe from the same release (Windows only).
                #[cfg(windows)]
                if let Err(err) = update_mihorod(status.version(), target.as_deref()).await {
                    println!(
                        "{} Failed to update the mihorod daemon: {:#}",
                        prefix.yellow(),
                        err
                    );
                }

                // Bring the daemon back if it was running before the update.
                #[cfg(windows)]
                if daemon_was_running {
                    match crate::daemon::mihorod_path() {
                        Ok(mihorod) if mihorod.exists() => {
                            match crate::daemon::restart(&mihorod, config_path) {
                                Ok(()) => println!("{} Restarted mihorod daemon", prefix.green()),
                                Err(err) => println!(
                                    "{} Failed to restart mihorod daemon: {:#}",
                                    prefix.yellow(),
                                    err
                                ),
                            }
                        }
                        _ => println!(
                            "{} mihorod daemon was running but is no longer installed",
                            prefix.yellow()
                        ),
                    }
                }

                println!(
                    "{} Updated to version {}",
                    prefix.green().bold(),
                    status.version().to_string().underline().green()
                );
                println!(
                    "{} Please restart mihoro for the new version to take effect",
                    prefix.yellow()
                );
            } else {
                println!(
                    "{} Already running the latest version ({})",
                    prefix.green(),
                    status.version().to_string().bold()
                );
            }
        }
        Err(e) if e.to_string().contains("permission") => {
            anyhow::bail!(
                "Permission denied. Ensure you have write access to the mihoro binary location."
            );
        }
        Err(e) if e.to_string().contains("network") || e.to_string().contains("connection") => {
            anyhow::bail!("Network error. Please check your internet connection and try again.");
        }
        Err(e) => return Err(e.into()),
    }

    Ok(())
}

/// Replace the `mihorod.exe` daemon binary with the one from the release the
/// CLI was just updated to. Windows only; the daemon must be stopped.
#[cfg(windows)]
async fn update_mihorod(version: &str, target: Option<&str>) -> Result<()> {
    let prefix = "mihoro:";
    let triple = match target {
        Some(target) => target.to_string(),
        None => self_update::get_target().to_string(),
    };
    let asset_name = format!("mihoro-{triple}.zip");

    let releases = self_update::backends::github::ReleaseList::configure()
        .repo_owner("chawyehsu")
        .repo_name("mihoro")
        .build()?
        .fetch_async()
        .await?;
    let release = releases
        .all()
        .iter()
        .find(|release| release.version() == version)
        .ok_or_else(|| anyhow::anyhow!("release {version} not found on GitHub"))?;
    let asset = release
        .assets()
        .iter()
        .find(|asset| asset.name() == asset_name)
        .ok_or_else(|| anyhow::anyhow!("asset `{asset_name}` not found in release {version}"))?;

    let temp_dir = tempfile::tempdir()?;
    let archive_path = temp_dir.path().join(asset.name());
    let mut archive_file = std::fs::File::create(&archive_path)?;
    self_update::Download::from_url(asset.download_url())
        .show_download_progress(true)
        .download_to_async(&mut archive_file)
        .await?;

    let exe_dir = std::env::current_exe()?
        .parent()
        .ok_or_else(|| anyhow::anyhow!("failed to resolve the mihoro install directory"))?
        .to_path_buf();
    let mihorod_target = exe_dir.join("mihorod.exe");
    crate::utils::extract_zip_entry(
        &archive_path,
        "mihorod.exe",
        &mihorod_target,
        format!("{prefix} ").as_str(),
    )?;
    Ok(())
}

/// Check if a new version is available without installing
pub async fn check_for_update() -> Result<Option<String>> {
    let prefix = "mihoro:";

    println!("{} Checking for available updates...", prefix.cyan());

    let releases = self_update::backends::github::ReleaseList::configure()
        .repo_owner("chawyehsu")
        .repo_name("mihoro")
        .build()?
        .fetch_async()
        .await?;

    if let Some(latest) = releases.latest() {
        let current = cargo_crate_version!();
        if latest.version() != current {
            return Ok(Some(latest.version().to_string()));
        }
    }
    Ok(None)
}
