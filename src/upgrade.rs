use anyhow::{Result, anyhow};
use colored::Colorize;
use self_update::cargo_crate_version;
use std::fs;
use std::path::{Path, PathBuf};

const REPO_OWNER: &str = "chawyehsu";
const REPO_NAME: &str = "mihoro";

/// Perform the upgrade to the latest version.
///
/// Ordering matters (see `BinaryPlan` in `mihoro.rs`): every network operation
/// - the version check and the release asset download - happens while the
/// mihomo proxy is still running, because the user may need that very proxy to
/// reach GitHub in the first place. Only the purely-local file swap happens
/// with the daemon torn down.
pub async fn run_upgrade(
    no_confirm: bool,
    target: Option<String>,
    config_path: &str,
) -> Result<()> {
    #[cfg(not(windows))]
    let _ = config_path;
    let prefix = "mihoro:";

    println!("{} Checking for mihoro updates...", prefix.cyan());

    let triple = match &target {
        Some(target) => target.clone(),
        None => self_update::get_target().to_string(),
    };
    let archive_name = if cfg!(windows) {
        format!("mihoro-{triple}.zip")
    } else {
        format!("mihoro-{triple}.tar.gz")
    };

    // 1. Version check - network, while mihomo is still up.
    let releases = self_update::backends::github::ReleaseList::configure()
        .repo_owner(REPO_OWNER)
        .repo_name(REPO_NAME)
        .build()?
        .fetch_async()
        .await?;
    let release = releases
        .latest()
        .ok_or_else(|| anyhow!("no releases found on GitHub"))?;

    let current = semver::Version::parse(cargo_crate_version!())?;
    let latest = semver::Version::parse(release.version())?;
    if latest <= current {
        println!(
            "{} Already running the latest version ({})",
            prefix.green(),
            current
        );
        return Ok(());
    }
    println!(
        "{} New version available: {}",
        prefix.cyan(),
        latest.to_string().bold().green()
    );

    if !no_confirm {
        let confirmed = dialoguer::Confirm::new()
            .with_prompt(format!("Update mihoro to version {latest}?"))
            .default(false)
            .interact()?;
        if !confirmed {
            println!("{} Upgrade cancelled", prefix.yellow());
            return Ok(());
        }
    }

    // 2. Download + extract the release asset - still all network. The daemon
    //    (and mihomo) keep running so a proxied connection keeps working.
    let asset = release
        .assets()
        .iter()
        .find(|asset| asset.name() == archive_name)
        .ok_or_else(|| {
            anyhow!(
                "asset `{archive_name}` not found in release {}",
                release.version()
            )
        })?;

    let temp_dir = tempfile::tempdir()?;
    let archive_path = temp_dir.path().join(asset.name());
    let mut archive_file = fs::File::create(&archive_path)?;
    self_update::Download::from_url(
        crate::utils::resolve_download_url(asset.download_url()).as_ref(),
    )
    .show_download_progress(true)
    .download_to_async(&mut archive_file)
    .await?;

    let new_binary_name = if cfg!(windows) {
        "mihoro.exe"
    } else {
        "mihoro"
    };
    let new_binary = temp_dir.path().join(new_binary_name);
    crate::utils::extract_archive_entry(
        &archive_path,
        new_binary_name,
        &new_binary,
        format!("{prefix} ").as_str(),
    )?;

    // 3. All network work is done. Tear things down and swap binaries -
    //    purely local file operations from here on.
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

    #[cfg(windows)]
    {
        // mihorod.exe is only locked while the daemon runs; it is stopped now.
        let new_mihorod = temp_dir.path().join("mihorod.exe");
        if new_mihorod.exists() {
            let mihorod_target = install_dir()?.join("mihorod.exe");
            fs::copy(&new_mihorod, &mihorod_target)?;
            println!("{} Updated mihorod daemon", prefix.green());
        } else {
            println!(
                "{} release asset does not contain mihorod.exe; skipping daemon update",
                prefix.yellow()
            );
        }
    }

    // Replace the running mihoro binary; self_replace handles the
    // running-executable semantics on every platform.
    self_replace::self_replace(&new_binary)?;

    println!(
        "{} Updated to version {}",
        prefix.green().bold(),
        latest.to_string().underline().green()
    );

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
        "{} Please restart mihoro for the new version to take effect",
        prefix.yellow()
    );
    Ok(())
}

fn install_dir() -> Result<PathBuf> {
    std::env::current_exe()?
        .parent()
        .map(Path::to_path_buf)
        .ok_or_else(|| anyhow!("failed to resolve the mihoro install directory"))
}

/// Check if a new version is available without installing
pub async fn check_for_update() -> Result<Option<String>> {
    let prefix = "mihoro:";

    println!("{} Checking for available updates...", prefix.cyan());

    let releases = self_update::backends::github::ReleaseList::configure()
        .repo_owner(REPO_OWNER)
        .repo_name(REPO_NAME)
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
