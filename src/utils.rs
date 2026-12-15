use std::{
    borrow::Cow,
    cmp::min,
    fs::{self, File},
    io::{self, BufWriter, Read, Seek, SeekFrom, Write},
    path::{Path, PathBuf},
    time::Duration,
};

use anyhow::{Context, Result, bail};
use base64::{Engine, prelude::BASE64_STANDARD};
use colored::Colorize;
use flate2::read::GzDecoder;
use futures_util::StreamExt;
use indicatif::{ProgressBar, ProgressStyle};
use reqwest::Client;
use tokio_retry::{
    Retry,
    strategy::{ExponentialBackoff, jitter},
};
use truncatable::Truncatable;

/// Total number of retries attempted on top of the initial request.
pub const MAX_RETRIES: usize = 3;
pub const DETAIL_PREFIX: &str = "   ";
pub const MIHORO_GITHUB_MIRROR_ENV: &str = "MIHORO_GITHUB_MIRROR";

/// Sibling staging path for an atomic download-then-rename into `path`.
fn staging_path(path: &Path) -> PathBuf {
    let file_name = path
        .file_name()
        .map(|name| name.to_string_lossy().to_string())
        .unwrap_or_else(|| "download".to_string());
    path.with_file_name(format!("{file_name}.tmp-{}", std::process::id()))
}

/// Shared retry strategy for HTTP operations.
///
/// Yields up to [`MAX_RETRIES`] retries (so up to `MAX_RETRIES + 1` total attempts) with
/// exponential backoff of ~1s, ~2s, ~4s, each with jitter and capped at 5s.
/// `ExponentialBackoff::from_millis(2).factor(500)` seeds `current = 2` and multiplies by
/// `base = 2` each step, so the yielded delays are `2 * 500`, `4 * 500`, `8 * 500`, ... ms
/// before jitter.
pub fn retry_strategy() -> impl Iterator<Item = Duration> {
    ExponentialBackoff::from_millis(2)
        .factor(500)
        .max_delay(Duration::from_secs(5))
        .map(jitter)
        .take(MAX_RETRIES)
}

/// Creates the parent directory for a given path if it does not exist.
///
/// # Arguments
///
/// * `path` - A string slice that holds the path for which the parent directory should be created.
pub fn create_parent_dir(path: &Path) -> Result<()> {
    // let parent_dir = Path::new(path)
    let parent_dir = path
        .parent()
        .with_context(|| format!("parent directory of `{}` invalid", path.to_string_lossy()))?;
    if !parent_dir.exists() {
        fs::create_dir_all(parent_dir)?;
    }
    Ok(())
}

fn github_mirror_base() -> Option<String> {
    let mirror = std::env::var(MIHORO_GITHUB_MIRROR_ENV).ok()?;
    let mirror = mirror.trim().trim_end_matches('/').to_string();
    if mirror.is_empty() {
        return None;
    }
    Some(mirror)
}

fn is_github_download_host(host: &str) -> bool {
    host == "github.com" || host.ends_with(".githubusercontent.com")
}

/// Prefix GitHub-hosted download urls with the configured mirror, if any.
///
/// This intentionally excludes `api.github.com` so API metadata requests continue to use
/// GitHub directly while large artifact downloads can still flow through a mirror.
pub fn resolve_download_url(url: &str) -> Cow<'_, str> {
    let Some(mirror) = github_mirror_base() else {
        return Cow::Borrowed(url);
    };

    let Ok(parsed) = reqwest::Url::parse(url) else {
        return Cow::Borrowed(url);
    };

    let Some(host) = parsed.host_str() else {
        return Cow::Borrowed(url);
    };

    if !is_github_download_host(host) {
        return Cow::Borrowed(url);
    }

    if url == mirror || url.starts_with(&format!("{mirror}/")) {
        return Cow::Borrowed(url);
    }

    Cow::Owned(format!("{mirror}/{url}"))
}

/// Download file from url to path with a reusable http client.
///
/// Performs the initial request, then retries up to [`MAX_RETRIES`] more times on any
/// failure (connection, HTTP status, stream, or IO error). Each attempt truncates the
/// temporary staging file; the destination is only replaced after a complete download.
pub async fn download_file(
    client: &Client,
    url: &str,
    path: &Path,
    user_agent: &str,
) -> Result<()> {
    let mut attempt = 0usize;
    Retry::start(retry_strategy(), || {
        // attempt = 0 is the initial request; retries are 1..=MAX_RETRIES.
        let retry_no = attempt;
        attempt += 1;
        async move {
            if retry_no > 0 {
                println!(
                    "{} Retrying download (attempt {}/{})...",
                    DETAIL_PREFIX.yellow(),
                    retry_no,
                    MAX_RETRIES
                );
            }
            download_file_once(client, url, path, user_agent).await
        }
    })
    .await
}

/// Single-shot download with progress bar. Called by [`download_file`] on each retry.
///
/// The payload is written to a sibling temporary file and renamed into place
/// only after the download completes. This has two benefits:
///
/// * a failed attempt never truncates or corrupts the existing file;
/// * the replacement works even while another process holds the target open.
///   mihomo memory-maps its geodata files, and a mapped section cannot be
///   written to in place on Windows (os error 1224,
///   `ERROR_USER_MAPPED_FILE`), but renaming over the mapped file works
///   because mihomo opens them with `FILE_SHARE_DELETE`.
///
/// Renders a progress bar if content-length is available from the url headers provided. If not,
/// renders a spinner to indicate that something is downloading. On failure the bar is cleared so
/// the next retry renders cleanly.
///
/// With reference from:
/// * https://github.com/mihaigalos/tutorials/blob/800d5acbc333fd4068622e9b3d870cb5b7d34e12/rust/download_with_progressbar/src/main.rs
/// * https://github.com/console-rs/indicatif/blob/2954b1a24ac5f1900a7861992e4825bff643c9e2/examples/yarnish.rs
///
/// Note: Allow `clippy::unused_io_amount` because we are writing downloaded chunks on the fly.
#[allow(clippy::unused_io_amount)]
async fn download_file_once(
    client: &Client,
    url: &str,
    path: &Path,
    user_agent: &str,
) -> Result<()> {
    let resolved_url = resolve_download_url(url);

    // Create parent directory for download destination if not exists
    create_parent_dir(path)?;

    // Stage the download next to the destination (same volume, so the final
    // rename is a cheap metadata operation).
    let temp_path = staging_path(path);

    // Create shared http client for multiple downloads when possible
    let res = client
        .get(resolved_url.as_ref())
        .header("User-Agent", user_agent)
        .send()
        .await
        .with_context(|| format!("failed to GET from '{}'", resolved_url.as_ref()))?;
    res.error_for_status_ref()?;

    // If content length is not available or 0, use a spinner instead of a progress bar
    let total_size = res.content_length().unwrap_or(0);
    let pb = ProgressBar::new(total_size);

    let bar_style = ProgressStyle::with_template(
        "{prefix:.cyan} Downloading {msg}\n{prefix:.cyan} {elapsed_precise} \
         [{bar:30.white/cyan}] {bytes}/{total_bytes} ({bytes_per_sec}, {eta})",
    )?
    .progress_chars("-> ");
    let spinner_style = ProgressStyle::with_template(
        "{prefix:.cyan} Downloading {wide_msg}\n{prefix:.cyan} \
         {spinner} {elapsed_precise} \u{2014} {bytes_per_sec}",
    )?;

    if total_size == 0 {
        pb.set_style(spinner_style);
    } else {
        pb.set_style(bar_style);
    }
    pb.set_prefix(DETAIL_PREFIX);

    let truncated_url = Truncatable::from(url)
        .truncator("...".into())
        .truncate(64)
        .underline();
    pb.set_message(format!("{truncated_url}"));

    // Perform the streamed write in a scoped async block so we can clean up the progress bar
    // regardless of success or failure. The payload goes to the staging file; the file handle
    // is dropped (and flushed) before the final rename below.
    let result: Result<()> = async {
        let mut file = File::create(&temp_path)?;
        let mut downloaded: u64 = 0;
        let mut stream = res.bytes_stream();

        while let Some(item) = stream.next().await {
            let chunk = item.with_context(|| "error while downloading file")?;

            file.write(&chunk)
                .with_context(|| "error while writing to file")?;
            if total_size != 0 {
                let new = min(downloaded + (chunk.len() as u64), total_size);
                downloaded = new;
                pb.set_position(new);
            } else {
                pb.inc(chunk.len() as u64);
            }
        }
        file.flush()?;
        Ok(())
    }
    .await;

    match &result {
        Ok(()) => {
            // Swap the fully downloaded file into place.
            if let Err(err) = fs::rename(&temp_path, path) {
                let _ = fs::remove_file(&temp_path);
                result?;
                return Err(err).with_context(|| {
                    format!(
                        "failed to move downloaded file into place at '{}'",
                        path.display()
                    )
                });
            }
            // Clear the progress bar and print a single summary line so the output
            // stays visually aligned inside the stage body output.
            pb.finish_and_clear();
            println!(
                "{} Downloaded to {}",
                DETAIL_PREFIX.cyan(),
                path.to_str().unwrap_or("").underline()
            );
        }
        // Clear the bar before the outer retry loop prints its next message.
        // The staging file is removed so a failed attempt leaves nothing behind.
        Err(_) => {
            pb.finish_and_clear();
            let _ = fs::remove_file(&temp_path);
        }
    }

    result
}

pub fn delete_file(path: &str, prefix: impl std::fmt::Display) -> Result<()> {
    // Delete file if exists
    if Path::new(path).exists() {
        fs::remove_file(path).map(|_| {
            println!("{} Removed {}", prefix, path.underline().yellow());
        })?;
    }
    Ok(())
}

pub fn extract_gzip(from_path: &Path, to_path: &str, prefix: impl std::fmt::Display) -> Result<()> {
    // Create parent directory for extraction dest if not exists
    create_parent_dir(Path::new(to_path))?;

    // Extract gzip file
    let mut archive = GzDecoder::new(File::open(from_path)?);
    let mut file = File::create(to_path)?;
    io::copy(&mut archive, &mut file)?;
    // fs::remove_file(gzip_path)?;
    println!("{} Extracted to {}", prefix, to_path.underline().yellow());
    Ok(())
}

/// Extract a single-file zip archive to `to_path`.
///
/// mihomo ships Windows release artifacts as zip archives containing the raw
/// executable; the first non-directory entry is extracted.
pub fn extract_zip(from_path: &Path, to_path: &str, prefix: impl std::fmt::Display) -> Result<()> {
    create_parent_dir(Path::new(to_path))?;

    let file = File::open(from_path)
        .with_context(|| format!("failed to open zip archive '{}'", from_path.display()))?;
    let mut archive = zip::ZipArchive::new(file)?;

    let index = (0..archive.len())
        .find(|&i| {
            archive
                .by_index(i)
                .map(|entry| !entry.is_dir())
                .unwrap_or(false)
        })
        .ok_or_else(|| anyhow::anyhow!("zip archive contains no files"))?;

    let entry_name = archive.by_index(index)?.name()?.to_string();
    let mut entry = archive.by_index(index)?;
    let mut file = File::create(to_path)?;
    io::copy(&mut entry, &mut file)?;

    println!(
        "{} Extracted {} to {}",
        prefix,
        entry_name,
        to_path.underline().yellow()
    );
    Ok(())
}

/// Extract the downloaded mihomo release artifact into place.
///
/// Dispatches on the target OS: Windows artifacts are zips, everything else is
/// a gzip of the raw binary.
pub fn extract_binary(
    from_path: &Path,
    to_path: &str,
    prefix: impl std::fmt::Display,
) -> Result<()> {
    if std::env::consts::OS == "windows" {
        extract_zip(from_path, to_path, prefix)
    } else {
        extract_gzip(from_path, to_path, prefix)
    }
}

/// Extract a named file from a zip archive to `to_path`.
///
/// Used by the self-updater to pull `mihorod.exe` out of the Windows release
/// asset (which also contains `mihoro.exe`).
pub fn extract_zip_entry(
    from_path: &Path,
    entry_name: &str,
    to_path: &Path,
    prefix: impl std::fmt::Display,
) -> Result<()> {
    create_parent_dir(to_path)?;

    let file = File::open(from_path)
        .with_context(|| format!("failed to open zip archive '{}'", from_path.display()))?;
    let mut archive = zip::ZipArchive::new(file)?;

    let index = (0..archive.len())
        .find(|&i| {
            archive
                .by_index(i)
                .ok()
                .and_then(|entry| entry.name().ok().map(|name| name.as_ref() == entry_name))
                .unwrap_or(false)
        })
        .ok_or_else(|| anyhow::anyhow!("`{entry_name}` not found in the zip archive"))?;

    let mut entry = archive.by_index(index)?;
    let mut file = File::create(to_path)?;
    io::copy(&mut entry, &mut file)?;

    println!(
        "{} Extracted {} to {}",
        prefix,
        entry_name,
        to_path.display().to_string().underline().yellow()
    );
    Ok(())
}

/// Extract a named file from a release archive (zip on Windows, tar.gz
/// elsewhere) to `to_path`.
pub fn extract_archive_entry(
    from_path: &Path,
    entry_name: &str,
    to_path: &Path,
    prefix: impl std::fmt::Display,
) -> Result<()> {
    if std::env::consts::OS == "windows" {
        extract_zip_entry(from_path, entry_name, to_path, prefix)
    } else {
        extract_tar_gz_entry(from_path, entry_name, to_path, prefix)
    }
}

/// Extract a named file from a tar.gz archive to `to_path`.
///
/// Used by the self-updater to pull the `mihoro` binary out of the Unix
/// release asset (which also contains `LICENSE` and `README.md`).
pub fn extract_tar_gz_entry(
    from_path: &Path,
    entry_name: &str,
    to_path: &Path,
    prefix: impl std::fmt::Display,
) -> Result<()> {
    create_parent_dir(to_path)?;

    let file = File::open(from_path)
        .with_context(|| format!("failed to open archive '{}'", from_path.display()))?;
    let decoder = GzDecoder::new(file);
    let mut archive = tar::Archive::new(decoder);

    let mut matched = false;
    for entry in archive.entries()? {
        let mut entry = entry?;
        let name = entry.path()?.to_string_lossy().to_string();
        if name == entry_name || name.ends_with(&format!("/{entry_name}")) {
            let mut out = File::create(to_path)?;
            io::copy(&mut entry, &mut out)?;
            matched = true;
            break;
        }
    }
    if !matched {
        bail!("`{entry_name}` not found in the tar.gz archive");
    }

    println!(
        "{} Extracted {} to {}",
        prefix,
        entry_name,
        to_path.display().to_string().underline().yellow()
    );
    Ok(())
}

/// Try and decode a base64 encoded file in place.
///
/// Decodes the base64 encoded content of a file in place and writes the decoded content back to the
/// file. If the file does not contain base64 encoded content, maintains the file as is.
///
/// # Arguments
///
/// * `filepath` - Path to the file to decode base64 content in place.
pub fn try_decode_base64_file_inplace(filepath: &str) -> Result<()> {
    // Open the file for reading and writing
    let mut file = File::options().read(true).write(true).open(filepath)?;
    let mut base64_buf = Vec::new();

    // Read the file content into the buffer
    file.read_to_end(&mut base64_buf)?;

    // Try to decode the base64 content
    match BASE64_STANDARD.decode(&base64_buf) {
        Ok(decoded_bytes) => {
            // Truncate the file and seek to the beginning
            file.set_len(0)?;
            file.seek(SeekFrom::Start(0))?;

            // Write the decoded bytes back to the file
            let mut writer = BufWriter::new(&file);
            writer.write_all(&decoded_bytes)?;
        }
        Err(_) => {
            // If decoding fails, do nothing and return Ok
            return Ok(());
        }
    }

    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::{
        fs,
        sync::{Mutex, OnceLock},
    };
    use tempfile::tempdir;

    fn env_lock() -> &'static Mutex<()> {
        static LOCK: OnceLock<Mutex<()>> = OnceLock::new();
        LOCK.get_or_init(|| Mutex::new(()))
    }

    #[test]
    fn test_create_parent_dir_creates_directories() -> Result<()> {
        let dir = tempdir()?;
        let nested_path = dir.path().join("nested/dir/file.txt");

        create_parent_dir(&nested_path)?;

        let parent = nested_path.parent().unwrap();
        assert!(parent.exists());
        Ok(())
    }

    #[test]
    fn test_delete_file_removes_existing_file() -> Result<()> {
        let dir = tempdir()?;
        let file_path = dir.path().join("test.txt");
        fs::write(&file_path, "test content")?;

        delete_file(file_path.to_str().unwrap(), "prefix")?;

        assert!(!file_path.exists());
        Ok(())
    }

    #[test]
    fn test_delete_file_handles_nonexistent_file() -> Result<()> {
        let dir = tempdir()?;
        let file_path = dir.path().join("nonexistent.txt");

        // Should not error on non-existent file
        delete_file(file_path.to_str().unwrap(), "prefix")?;
        assert!(!file_path.exists());

        Ok(())
    }

    #[test]
    fn test_extract_gzip() -> Result<()> {
        let dir = tempdir()?;
        let gzip_path = dir.path().join("test.gz");
        let output_path = dir.path().join("output.txt");

        // Create a simple gzip file
        use flate2::Compression;
        use flate2::write::GzEncoder;
        use std::io::Write;

        let gzip_file = fs::File::create(&gzip_path)?;
        let mut encoder = GzEncoder::new(gzip_file, Compression::default());
        encoder.write_all(b"test content")?;
        encoder.finish()?;

        extract_gzip(&gzip_path, output_path.to_str().unwrap(), "prefix")?;

        let content = fs::read_to_string(&output_path)?;
        assert_eq!(content, "test content");

        Ok(())
    }

    #[test]
    fn test_extract_zip_extracts_first_file_entry() -> Result<()> {
        let dir = tempdir()?;
        let zip_path = dir.path().join("test.zip");
        let output_path = dir.path().join("output.bin");

        // Create a simple single-file zip archive
        use std::io::Write;
        use zip::write::SimpleFileOptions;

        let zip_file = fs::File::create(&zip_path)?;
        let mut writer = zip::ZipWriter::new(zip_file);
        writer.start_file("mihomo.exe", SimpleFileOptions::default())?;
        writer.write_all(b"test content")?;
        writer.finish()?;

        extract_zip(&zip_path, output_path.to_str().unwrap(), "prefix")?;

        let content = fs::read(&output_path)?;
        assert_eq!(content, b"test content");

        Ok(())
    }

    #[test]
    fn test_extract_tar_gz_entry_extracts_named_file() -> Result<()> {
        let dir = tempdir()?;
        let tgz_path = dir.path().join("test.tar.gz");
        let output_path = dir.path().join("output.bin");

        use flate2::Compression;
        use flate2::write::GzEncoder;
        use tar::Builder;

        let tar_gz = fs::File::create(&tgz_path)?;
        let encoder = GzEncoder::new(tar_gz, Compression::default());
        let mut builder = Builder::new(encoder);

        let content = b"binary content";
        let mut header = tar::Header::new_gnu();
        header.set_size(content.len() as u64);
        header.set_mode(0o755);
        header.set_cksum();
        builder.append_data(&mut header, "mihoro", &content[..])?;

        let license = b"MIT\n";
        let mut header = tar::Header::new_gnu();
        header.set_size(license.len() as u64);
        header.set_mode(0o644);
        header.set_cksum();
        builder.append_data(&mut header, "LICENSE", &license[..])?;

        builder.into_inner()?.finish()?;

        extract_tar_gz_entry(&tgz_path, "mihoro", &output_path, "prefix")?;
        assert_eq!(fs::read(&output_path)?, content);

        Ok(())
    }

    #[test]
    fn test_try_decode_base64_file_inplace_valid_base64() -> Result<()> {
        let dir = tempdir()?;
        let file_path = dir.path().join("test.txt");

        let encoded = base64::engine::general_purpose::STANDARD.encode("test content");
        fs::write(&file_path, &encoded)?;

        try_decode_base64_file_inplace(file_path.to_str().unwrap())?;

        let decoded = fs::read_to_string(&file_path)?;
        assert_eq!(decoded, "test content");

        Ok(())
    }

    #[test]
    fn test_try_decode_base64_file_inplace_invalid_base64() -> Result<()> {
        let dir = tempdir()?;
        let file_path = dir.path().join("test.txt");

        fs::write(&file_path, "not valid base64!!!")?;

        // Should not error on invalid base64
        try_decode_base64_file_inplace(file_path.to_str().unwrap())?;

        // File should remain unchanged
        let content = fs::read_to_string(&file_path)?;
        assert_eq!(content, "not valid base64!!!");

        Ok(())
    }

    #[test]
    fn test_resolve_download_url_uses_mirror_for_github_downloads() {
        let _guard = env_lock().lock().unwrap();
        unsafe { std::env::set_var(MIHORO_GITHUB_MIRROR_ENV, "https://gh-proxy.org/") };

        let resolved = resolve_download_url(
            "https://github.com/MetaCubeX/mihomo/releases/latest/download/version.txt",
        );
        assert_eq!(
            resolved.as_ref(),
            "https://gh-proxy.org/https://github.com/MetaCubeX/mihomo/releases/latest/download/version.txt"
        );

        unsafe { std::env::remove_var(MIHORO_GITHUB_MIRROR_ENV) };
    }

    #[test]
    fn test_resolve_download_url_keeps_non_github_urls_and_api_urls() {
        let _guard = env_lock().lock().unwrap();
        unsafe { std::env::set_var(MIHORO_GITHUB_MIRROR_ENV, "https://gh-proxy.org") };

        assert_eq!(
            resolve_download_url("https://example.com/file.tar.gz").as_ref(),
            "https://example.com/file.tar.gz"
        );
        assert_eq!(
            resolve_download_url("https://api.github.com/repos/spencerwooo/mihoro/releases/latest")
                .as_ref(),
            "https://api.github.com/repos/spencerwooo/mihoro/releases/latest"
        );

        unsafe { std::env::remove_var(MIHORO_GITHUB_MIRROR_ENV) };
    }
}
