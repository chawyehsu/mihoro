use anyhow::{Result, anyhow, bail};
use colored::Colorize;
use self_update::cargo_crate_version;
use self_update::http_client::header::{ACCEPT, HeaderMap, HeaderValue};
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
pub async fn run_upgrade(no_confirm: bool, target: Option<String>) -> Result<()> {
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
    // `asset.download_url()` is the GitHub API asset endpoint, which serves
    // JSON metadata unless the request asks for the raw binary. The internal
    // `Update` flow sets this header itself; the hand-rolled download must
    // too.
    let mut headers = HeaderMap::new();
    headers.insert(ACCEPT, HeaderValue::from_static("application/octet-stream"));
    self_update::Download::from_url(
        crate::utils::resolve_download_url(asset.download_url()).as_ref(),
    )
    .replace_headers(headers)
    .show_download_progress(true)
    .download_to_async(&mut archive_file)
    .await?;

    crate::utils::extract_release_archive(
        &archive_path,
        temp_dir.path(),
        format!("{prefix} ").as_str(),
    )?;

    let new_binary_name = if cfg!(windows) {
        "mihoro.exe"
    } else {
        "mihoro"
    };
    let new_binary = temp_dir.path().join(new_binary_name);
    if !new_binary.exists() {
        bail!("`{new_binary_name}` not found in the release asset");
    }

    #[cfg(windows)]
    let new_mihorod = {
        let path = temp_dir.path().join("mihorod.exe");
        if path.exists() {
            Some(path)
        } else {
            println!(
                "{} release asset does not contain mihorod.exe; skipping daemon update",
                prefix.yellow()
            );
            None
        }
    };

    // 3. All network work is done. Tear things down and swap binaries -
    //    purely local file operations from here on.
    #[cfg(windows)]
    let daemon_was_running = crate::daemon::is_running();
    #[cfg(windows)]
    let stop_error = if daemon_was_running {
        println!(
            "{} Stopping the mihorod daemon for the update...",
            prefix.cyan()
        );
        // A partial failure here (e.g. termination denied after the daemon
        // was killed) must not abort before the restoration attempt below -
        // that would leave the user's proxy down with nothing reporting it.
        crate::daemon::stop().err()
    } else {
        None
    };

    // The swap runs with the daemon stopped, so the daemon must be restored
    // below whether the swap succeeds or fails - a failed upgrade must not
    // leave the user's previously working proxy down.
    let swap = || -> Result<()> {
        #[cfg(windows)]
        if let Some(new_mihorod) = new_mihorod {
            // mihorod.exe is only locked while the daemon runs; it is stopped
            // now. Stage the replacement so a failed copy cannot truncate the
            // installed daemon binary.
            let install_dir = install_dir()?;
            let mihorod_target = install_dir.join("mihorod.exe");
            let mihorod_staging = install_dir.join("mihorod.exe.new");
            let staged = fs::copy(&new_mihorod, &mihorod_staging)
                .and_then(|_| fs::rename(&mihorod_staging, &mihorod_target));
            if let Err(err) = staged {
                let _ = fs::remove_file(&mihorod_staging);
                bail!("failed to replace the mihorod daemon binary: {err}");
            }
            println!("{} Updated mihorod daemon", prefix.green());
        }
        // Replace the running mihoro binary; self_replace handles the
        // running-executable semantics on every platform.
        self_replace::self_replace(&new_binary)?;
        Ok(())
    };

    #[cfg(windows)]
    let swap_result = if stop_error.is_some() {
        // The daemon could not be quiesced; do not touch the binaries while
        // the proxy is still running. The stop error surfaces below, after
        // the restoration attempt.
        Ok(())
    } else {
        swap()
    };
    #[cfg(not(windows))]
    let swap_result = swap();

    // Restore the daemon whether the swap succeeded or failed.
    #[cfg(windows)]
    let restart_error = if daemon_was_running {
        match crate::daemon::mihorod_path() {
            Ok(mihorod) if mihorod.exists() => {
                // The daemon re-reads the rendered definition itself, which
                // is the answer to "what was running": there is only ever
                // one definition. The daemon is already stopped, so start.
                match crate::daemon::start(&mihorod) {
                    Ok(()) => {
                        println!("{} Restarted mihorod daemon", prefix.green());
                        None
                    }
                    Err(err) => {
                        println!(
                            "{} Failed to restart mihorod daemon: {:#}",
                            prefix.yellow(),
                            err
                        );
                        Some(err)
                    }
                }
            }
            _ => {
                println!(
                    "{} mihorod daemon was running but is no longer installed",
                    prefix.yellow()
                );
                Some(anyhow!(
                    "mihorod daemon was running but is no longer installed"
                ))
            }
        }
    } else {
        None
    };

    // Surface failures only after restoration was attempted, in the order
    // they happened, so an upgrade cannot claim success with the proxy down.
    #[cfg(windows)]
    if let Some(err) = stop_error {
        return Err(err);
    }
    swap_result?;
    #[cfg(windows)]
    if let Some(err) = restart_error {
        return Err(err);
    }

    println!(
        "{} Updated to version {}",
        prefix.green().bold(),
        latest.to_string().underline().green()
    );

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
