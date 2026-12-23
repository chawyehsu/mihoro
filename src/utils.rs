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

/// Follow a symlinked download destination so a staged rename lands on its
/// target (as the previous in-place write did) instead of replacing the link
/// itself. Destinations that do not exist yet (first download) keep their
/// path.
fn resolve_destination(path: &Path) -> PathBuf {
    fs::canonicalize(path).unwrap_or_else(|_| path.to_path_buf())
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
async fn download_file_once(
    client: &Client,
    url: &str,
    path: &Path,
    user_agent: &str,
) -> Result<()> {
    let resolved_url = resolve_download_url(url);

    // Create parent directory for download destination if not exists
    create_parent_dir(path)?;
    let display_path = path.to_path_buf();

    // Stage next to the resolved destination (same volume, so the final
    // rename is a cheap metadata operation).
    let path: &Path = &resolve_destination(path);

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
        // Created owner-only from the outset: credential-bearing payloads
        // must not be readable by other local users during the download
        // window. `preserve_dest_permissions` restores the destination's
        // (possibly wider) mode after the payload is fully written.
        #[cfg(unix)]
        let mut file = {
            use std::os::unix::fs::OpenOptionsExt;
            fs::OpenOptions::new()
                .write(true)
                .create(true)
                .truncate(true)
                .mode(0o600)
                .open(&temp_path)?
        };
        #[cfg(not(unix))]
        let mut file = File::create(&temp_path)?;
        let mut downloaded: u64 = 0;
        let mut stream = res.bytes_stream();

        while let Some(item) = stream.next().await {
            let chunk = item.with_context(|| "error while downloading file")?;

            file.write_all(&chunk)
                .with_context(|| "error while writing to file")?;
            if total_size != 0 {
                let new = min(downloaded + (chunk.len() as u64), total_size);
                downloaded = new;
                pb.set_position(new);
            } else {
                pb.inc(chunk.len() as u64);
            }
        }
        Ok(())
    }
    .await;

    match &result {
        Ok(()) => {
            // Copy the replaced file's permissions/security onto the staging
            // file before the rename (unix: mode bits, Windows: DACL), so a
            // user-tightened destination is not silently widened.
            preserve_dest_permissions(&temp_path, path);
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
                display_path.to_str().unwrap_or("").underline()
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

/// On unix, copy the destination's permissions onto the staging file that is
/// about to replace it.
///
/// A staging file is created with default umask permissions, so renaming it
/// over an existing destination would reset a user-tightened mode (e.g. 0600
/// on a subscription config containing credentials) to the umask default.
#[cfg(unix)]
fn preserve_dest_permissions(staging: &Path, dest: &Path) {
    if let Ok(meta) = fs::metadata(dest) {
        let _ = fs::set_permissions(staging, meta.permissions());
    }
}

/// On Windows, copy the destination's DACL onto the staging file that is
/// about to replace it.
///
/// A staged file inherits the directory's ACL, so renaming it over a
/// destination whose inheritance was explicitly broken (a tightened DACL)
/// would silently widen access to the replacement. Best-effort: failures are
/// ignored and the replacement keeps the directory-inherited ACL.
#[cfg(windows)]
fn preserve_dest_permissions(staging: &Path, dest: &Path) {
    use std::os::windows::ffi::OsStrExt;
    use windows_sys::Win32::Foundation::{ERROR_SUCCESS, LocalFree};
    use windows_sys::Win32::Security::Authorization::{
        GetNamedSecurityInfoW, SE_FILE_OBJECT, SetNamedSecurityInfoW,
    };
    use windows_sys::Win32::Security::{
        DACL_SECURITY_INFORMATION, GetSecurityDescriptorControl,
        PROTECTED_DACL_SECURITY_INFORMATION, PSECURITY_DESCRIPTOR, SE_DACL_PROTECTED,
    };

    fn wide(path: &Path) -> Vec<u16> {
        path.as_os_str()
            .encode_wide()
            .chain(std::iter::once(0))
            .collect()
    }

    unsafe {
        let dest_w = wide(dest);
        let mut sd: PSECURITY_DESCRIPTOR = std::ptr::null_mut();
        let mut dacl = std::ptr::null_mut();
        if GetNamedSecurityInfoW(
            dest_w.as_ptr(),
            SE_FILE_OBJECT,
            DACL_SECURITY_INFORMATION,
            std::ptr::null_mut(),
            std::ptr::null_mut(),
            &mut dacl,
            std::ptr::null_mut(),
            &mut sd,
        ) != ERROR_SUCCESS
        {
            return;
        }

        // Preserve whether the destination's DACL was protected from
        // inheritance so the replacement keeps the same hardening.
        let mut control: u16 = 0;
        let mut revision: u32 = 0;
        let protected = if GetSecurityDescriptorControl(sd, &mut control, &mut revision) != 0
            && control & SE_DACL_PROTECTED != 0
        {
            PROTECTED_DACL_SECURITY_INFORMATION
        } else {
            0
        };

        let mut staging_w = wide(staging);
        SetNamedSecurityInfoW(
            staging_w.as_mut_ptr(),
            SE_FILE_OBJECT,
            DACL_SECURITY_INFORMATION | protected,
            std::ptr::null_mut(),
            std::ptr::null_mut(),
            dacl,
            std::ptr::null_mut(),
        );

        LocalFree(sd);
    }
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

/// Extract (gunzip) a gzip file into `dest_dir`.
///
/// The decompressed content is written as `dest_dir/<file stem>`, e.g.
/// `mihomo-linux-amd64.gz` extracts to `mihomo-linux-amd64`.
pub fn extract_gzip(
    from_path: &Path,
    dest_dir: &Path,
    prefix: impl std::fmt::Display,
) -> Result<()> {
    fs::create_dir_all(dest_dir)?;

    let file_name = from_path
        .file_stem()
        .map(|name| name.to_string_lossy().to_string())
        .context("failed to determine the extracted file name")?;
    let to_path = dest_dir.join(file_name);

    let mut archive = GzDecoder::new(File::open(from_path)?);
    let mut file = File::create(&to_path)?;
    io::copy(&mut archive, &mut file)?;

    println!(
        "{} Extracted to {}",
        prefix,
        to_path.display().to_string().underline().yellow()
    );
    Ok(())
}

/// Extract all entries of a zip archive into `dest_dir`.
pub fn extract_zip(
    from_path: &Path,
    dest_dir: &Path,
    prefix: impl std::fmt::Display,
) -> Result<()> {
    fs::create_dir_all(dest_dir)?;

    let file = File::open(from_path)
        .with_context(|| format!("failed to open zip archive '{}'", from_path.display()))?;
    let mut archive = zip::ZipArchive::new(file)?;
    archive
        .extract(dest_dir)
        .with_context(|| format!("failed to extract zip archive '{}'", from_path.display()))?;

    println!(
        "{} Extracted archive to {}",
        prefix,
        dest_dir.display().to_string().underline().yellow()
    );
    Ok(())
}

/// Copy the mihomo binary from the downloaded release artifact into place.
///
/// Dispatches on the target OS: Windows artifacts are zips, everything else is
/// a gzip of the raw binary. The archive is extracted whole into a temporary
/// directory and the mihomo binary (the extracted file named with a `mihomo`
/// prefix) is copied to `to_path`.
pub fn copy_mihomo(from_path: &Path, to_path: &str, prefix: impl std::fmt::Display) -> Result<()> {
    let temp_dir = tempfile::tempdir()?;
    if std::env::consts::OS == "windows" {
        extract_zip(from_path, temp_dir.path(), &prefix)?;
    } else {
        extract_gzip(from_path, temp_dir.path(), &prefix)?;
    }
    let binary = match fs::read_dir(temp_dir.path())?.next() {
        Some(Ok(entry)) if entry.path().is_file() => entry.path(),
        _ => bail!("no mihomo binary found in the extracted archive"),
    };
    create_parent_dir(Path::new(to_path))?;
    fs::copy(&binary, Path::new(to_path))
        .with_context(|| format!("failed to copy '{}' to '{}'", binary.display(), to_path))?;
    println!("{} Extracted to {}", prefix, to_path.underline().yellow());
    Ok(())
}

/// Extract all entries of a tar.gz archive into `dest_dir`.
pub fn extract_tar_gz(
    from_path: &Path,
    dest_dir: &Path,
    prefix: impl std::fmt::Display,
) -> Result<()> {
    fs::create_dir_all(dest_dir)?;

    let file = File::open(from_path)
        .with_context(|| format!("failed to open archive '{}'", from_path.display()))?;
    let decoder = GzDecoder::new(file);
    let mut archive = tar::Archive::new(decoder);
    archive
        .unpack(dest_dir)
        .with_context(|| format!("failed to extract archive '{}'", from_path.display()))?;

    println!(
        "{} Extracted archive to {}",
        prefix,
        dest_dir.display().to_string().underline().yellow()
    );
    Ok(())
}

/// Extract all entries of the mihoro release archive into `dest_dir`.
///
/// Windows release assets are zips; assets for every other platform are
/// tar.gz archives. Callers copy the files they need out of `dest_dir`.
pub fn extract_release_archive(
    from_path: &Path,
    dest_dir: &Path,
    prefix: impl std::fmt::Display,
) -> Result<()> {
    if std::env::consts::OS == "windows" {
        extract_zip(from_path, dest_dir, prefix)
    } else {
        extract_tar_gz(from_path, dest_dir, prefix)
    }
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

    /// The staged replacement must follow a symlinked destination and land on
    /// its target (matching the previous in-place write), not replace the
    /// link itself.
    #[cfg(unix)]
    #[test]
    fn test_resolve_destination_follows_symlink() -> Result<()> {
        use std::os::unix::fs::symlink;

        let dir = tempdir()?;
        let target = dir.path().join("target.yaml");
        fs::write(&target, b"x")?;
        let link = dir.path().join("link.yaml");
        symlink(&target, &link)?;
        // Compare canonically: if TMPDIR contains a symlink component, the
        // resolver resolves it while the plain path keeps it.
        let expected = fs::canonicalize(&target)?;
        assert_eq!(resolve_destination(&link), expected);

        // Destinations that do not exist yet keep their path.
        let absent = dir.path().join("absent.yaml");
        assert_eq!(resolve_destination(&absent), absent);
        Ok(())
    }

    /// Replacing a destination must not widen a user-tightened mode: the
    /// staging file inherits the replaced file's permissions before the
    /// rename.
    #[cfg(unix)]
    #[test]
    fn test_preserve_dest_permissions_copies_mode() -> Result<()> {
        use std::os::unix::fs::PermissionsExt;

        let dir = tempdir()?;
        let dest = dir.path().join("config.yaml");
        fs::write(&dest, b"old")?;
        fs::set_permissions(&dest, fs::Permissions::from_mode(0o600))?;

        let staging = dir.path().join("config.yaml.tmp-123");
        fs::write(&staging, b"new")?;
        preserve_dest_permissions(&staging, &dest);

        let mode = fs::metadata(&staging)?.permissions().mode();
        assert_eq!(mode & 0o777, 0o600);
        Ok(())
    }

    /// A missing destination (first download) is simply left alone.
    #[cfg(unix)]
    #[test]
    fn test_preserve_dest_permissions_ignores_missing_destination() -> Result<()> {
        let dir = tempdir()?;
        let staging = dir.path().join("new.tmp");
        fs::write(&staging, b"new")?;
        preserve_dest_permissions(&staging, &dir.path().join("absent"));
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
        let out_dir = dir.path().join("out");

        // Create a simple gzip file
        use flate2::Compression;
        use flate2::write::GzEncoder;
        use std::io::Write;

        let gzip_file = fs::File::create(&gzip_path)?;
        let mut encoder = GzEncoder::new(gzip_file, Compression::default());
        encoder.write_all(b"test content")?;
        encoder.finish()?;

        extract_gzip(&gzip_path, &out_dir, "prefix")?;

        // The content is extracted under the archive's file stem.
        let content = fs::read_to_string(out_dir.join("test"))?;
        assert_eq!(content, "test content");

        Ok(())
    }

    #[test]
    fn test_extract_zip_extracts_all_entries() -> Result<()> {
        let dir = tempdir()?;
        let zip_path = dir.path().join("test.zip");
        let out_dir = dir.path().join("out");

        // Create a multi-file zip archive
        use std::io::Write;
        use zip::write::SimpleFileOptions;

        let zip_file = fs::File::create(&zip_path)?;
        let mut writer = zip::ZipWriter::new(zip_file);
        writer.start_file("mihomo.exe", SimpleFileOptions::default())?;
        writer.write_all(b"test content")?;
        writer.finish()?;

        extract_zip(&zip_path, &out_dir, "prefix")?;

        let content = fs::read(out_dir.join("mihomo.exe"))?;
        assert_eq!(content, b"test content");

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
