//! Windows daemon support.
//!
//! On Windows, mihoro does not register an OS service (see
//! `docs/adr/0001-daemon-not-scm-service-on-windows.md`): instead, `mihorod`
//! is mihoro's own long-running supervisor. It spawns the mihomo child, pipes
//! its stdout/stderr into a rotating log file, restarts it with exponential
//! backoff, and keeps both processes in a Job Object so that terminating the
//! daemon always tears down the child.
//!
//! Coordination with `mihoro` happens through PID files under
//! `~/.local/state/mihoro` - no sockets, no named pipes.

use std::fs::{self, File};
use std::io::{self, BufRead, Read, Seek, SeekFrom, Write};
use std::os::windows::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::{Duration, Instant};

use anyhow::{Context, Result, anyhow, bail};
use shellexpand::tilde;
use windows_sys::Win32::Foundation::{CloseHandle, HANDLE, WAIT_TIMEOUT};
use windows_sys::Win32::System::JobObjects::{
    AssignProcessToJobObject, CreateJobObjectW, JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE,
    JOBOBJECT_EXTENDED_LIMIT_INFORMATION, JobObjectExtendedLimitInformation,
    SetInformationJobObject,
};
use windows_sys::Win32::System::Threading::{
    CREATE_BREAKAWAY_FROM_JOB, CREATE_NEW_PROCESS_GROUP, CREATE_NO_WINDOW, DETACHED_PROCESS,
    GetCurrentProcess, OpenProcess, PROCESS_QUERY_LIMITED_INFORMATION, PROCESS_TERMINATE,
    TerminateProcess, WaitForSingleObject,
};

/// The daemon state root, shared by `mihoro` and `mihorod`.
pub const DAEMON_STATE_ROOT: &str = "~/.local/state/mihoro";
pub use crate::config::DEFAULT_CONFIG_PATH;
/// Delay before the first mihomo spawn - the analog of systemd's
/// `ExecStartPre=/usr/bin/sleep 1s`, giving a logon session time to settle.
const START_DELAY: Duration = Duration::from_secs(1);
const INITIAL_BACKOFF: Duration = Duration::from_secs(1);
const MAX_BACKOFF: Duration = Duration::from_secs(30);
/// A child that stayed up this long is considered stable and resets backoff.
const STABLE_AFTER: Duration = Duration::from_secs(60);
const MAX_LOG_BYTES: u64 = 5 * 1024 * 1024;
const NUMBER_OF_ROTATED_LOGS: usize = 3;

/// Fixed locations of everything the daemon and `mihoro` coordinate on.
pub struct DaemonLayout {
    pub state_root: PathBuf,
    pub daemon_pid_file: PathBuf,
    pub mihomo_pid_file: PathBuf,
    pub log_dir: PathBuf,
    pub log_file: PathBuf,
}

impl Default for DaemonLayout {
    fn default() -> Self {
        let state_root = PathBuf::from(tilde(DAEMON_STATE_ROOT).to_string());
        let log_dir = state_root.join("logs");
        Self {
            daemon_pid_file: state_root.join("daemon.pid"),
            mihomo_pid_file: state_root.join("mihomo.pid"),
            log_file: log_dir.join("mihomo.log"),
            log_dir,
            state_root,
        }
    }
}

/// Shared, lock-guarded handle to the daemon log.
type SharedLog = Arc<Mutex<RotatingLog>>;

fn log_line(log: &SharedLog, message: &str) {
    if let Ok(mut log) = log.lock() {
        log.write_line(message);
    }
}

// ---------------------------------------------------------------------------
// PID files and process handles
// ---------------------------------------------------------------------------

fn read_pid(path: &Path) -> Option<u32> {
    fs::read_to_string(path).ok()?.trim().parse().ok()
}

fn write_pid(path: &Path, pid: u32) -> Result<()> {
    fs::write(path, pid.to_string())?;
    Ok(())
}

/// `SYNCHRONIZE` access right - required to wait on a process handle, but not
/// part of `PROCESS_QUERY_LIMITED_INFORMATION`. Defined locally because the
/// windows-sys constant sits behind an unrelated feature flag.
const SYNCHRONIZE: u32 = 0x0010_0000;

/// Whether a process with the given PID is alive right now.
pub fn pid_is_alive(pid: u32) -> bool {
    if pid == 0 {
        return false;
    }
    unsafe {
        let handle = OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION | SYNCHRONIZE, 0, pid);
        if handle.is_null() {
            return false;
        }
        let result = WaitForSingleObject(handle, 0);
        CloseHandle(handle);
        result == WAIT_TIMEOUT
    }
}

/// Terminate a process by PID. Returns `true` if termination was issued and
/// `false` if the process could not be opened (already gone, or permissions).
fn terminate_pid(pid: u32) -> bool {
    unsafe {
        let handle = OpenProcess(PROCESS_TERMINATE | SYNCHRONIZE, 0, pid);
        if handle.is_null() {
            return false;
        }
        let ok = TerminateProcess(handle, 1);
        if ok != 0 {
            // Give the kernel a moment so PID file cleanup below is honest.
            WaitForSingleObject(handle, 5000);
        }
        CloseHandle(handle);
        ok != 0
    }
}

/// Put the current process (and, by inheritance, every child it spawns) into a
/// Job Object that kills all members when the last handle closes. This is what
/// guarantees a terminated daemon never leaves an orphaned mihomo behind.
unsafe fn setup_job_object() -> Result<HANDLE> {
    unsafe {
        let job = CreateJobObjectW(std::ptr::null(), std::ptr::null());
        if job.is_null() {
            bail!("CreateJobObjectW failed");
        }

        let mut info: JOBOBJECT_EXTENDED_LIMIT_INFORMATION = std::mem::zeroed();
        info.BasicLimitInformation.LimitFlags = JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE;
        let ok = SetInformationJobObject(
            job,
            JobObjectExtendedLimitInformation,
            &info as *const _ as *const core::ffi::c_void,
            std::mem::size_of::<JOBOBJECT_EXTENDED_LIMIT_INFORMATION>() as u32,
        );
        if ok == 0 {
            CloseHandle(job);
            bail!("SetInformationJobObject failed");
        }

        if AssignProcessToJobObject(job, GetCurrentProcess()) == 0 {
            CloseHandle(job);
            bail!("AssignProcessToJobObject failed");
        }

        Ok(job)
    }
}

// ---------------------------------------------------------------------------
// Rotating log
// ---------------------------------------------------------------------------

/// Append-only log file with size-capped rotation: `mihomo.log` rotates to
/// `mihomo.log.1`, ..., keeping [`NUMBER_OF_ROTATED_LOGS`] old files.
pub struct RotatingLog {
    path: PathBuf,
    max_bytes: u64,
    keep: usize,
    file: Option<File>,
    written: u64,
}

impl RotatingLog {
    pub fn new(path: PathBuf, max_bytes: u64, keep: usize) -> Self {
        Self {
            path,
            max_bytes,
            keep,
            file: None,
            written: 0,
        }
    }

    /// Append one line, timestamping it and rotating when the cap is reached.
    /// Write failures are swallowed: a full disk must not kill the daemon.
    pub fn write_line(&mut self, line: &str) {
        let line = line.trim_end_matches(['\r', '\n']);
        let stamped = format!("{} {}\n", timestamp(), line);

        if self.file.is_none() && self.open().is_err() {
            return;
        }
        if self.written + stamped.len() as u64 > self.max_bytes {
            self.rotate();
        }
        if let Some(file) = self.file.as_mut()
            && file.write_all(stamped.as_bytes()).is_ok()
        {
            self.written += stamped.len() as u64;
        }
    }

    fn open(&mut self) -> io::Result<()> {
        if let Some(parent) = self.path.parent() {
            fs::create_dir_all(parent)?;
        }
        let file = File::options().create(true).append(true).open(&self.path)?;
        self.written = file.metadata().map(|meta| meta.len()).unwrap_or(0);
        self.file = Some(file);
        Ok(())
    }

    fn rotate(&mut self) {
        self.file = None;
        for index in (1..self.keep).rev() {
            let _ = fs::rename(self.rotated_path(index), self.rotated_path(index + 1));
        }
        let _ = fs::rename(&self.path, self.rotated_path(1));
        if self.open().is_err() {
            self.file = None;
        }
    }

    fn rotated_path(&self, index: usize) -> PathBuf {
        PathBuf::from(format!("{}.{}", self.path.display(), index))
    }
}

/// RFC 3339 timestamp with subsecond precision stripped.
fn timestamp() -> String {
    let now = jiff::Timestamp::now().to_string();
    now.split('.').next().unwrap_or(&now).to_string()
}

// ---------------------------------------------------------------------------
// Daemon status and control (used by `mihoro`)
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DaemonStatus {
    pub daemon_pid: Option<u32>,
    pub daemon_alive: bool,
    pub mihomo_pid: Option<u32>,
    pub mihomo_alive: bool,
}

/// Snapshot of the daemon and its mihomo child, based on PID files.
pub fn status() -> DaemonStatus {
    let layout = DaemonLayout::default();
    let daemon_pid = read_pid(&layout.daemon_pid_file);
    let mihomo_pid = read_pid(&layout.mihomo_pid_file);
    DaemonStatus {
        daemon_alive: daemon_pid.is_some_and(pid_is_alive),
        mihomo_alive: mihomo_pid.is_some_and(pid_is_alive),
        daemon_pid,
        mihomo_pid,
    }
}

/// Whether a daemon process is currently running.
pub fn is_running() -> bool {
    status().daemon_alive
}

/// Print a human-readable status summary and return a systemctl-style exit
/// code: 0 when running, 3 when not.
pub fn print_status() -> u32 {
    let status = status();
    match (status.daemon_alive, status.mihomo_alive) {
        (true, true) => println!(
            "mihorod (pid {}) is running; mihomo (pid {}) is running",
            status.daemon_pid.unwrap_or_default(),
            status.mihomo_pid.unwrap_or_default()
        ),
        (true, false) => println!(
            "mihorod (pid {}) is running; mihomo is not running",
            status.daemon_pid.unwrap_or_default()
        ),
        (false, _) => println!("mihorod is not running"),
    }
    u32::from(status.daemon_alive)
}

/// Stop the daemon and its mihomo child.
///
/// Terminating the daemon is normally enough (Job Object `KILL_ON_JOB_CLOSE`),
/// but the child PID is terminated too as a belt-and-braces measure, and stale
/// PID files are always cleaned up. Idempotent: stopping a stopped daemon is a
/// no-op, mirroring `systemctl --user stop` on an inactive unit.
pub fn stop() -> Result<()> {
    let layout = DaemonLayout::default();

    if let Some(pid) = read_pid(&layout.daemon_pid_file)
        && pid_is_alive(pid)
    {
        terminate_pid(pid);
    }
    if let Some(pid) = read_pid(&layout.mihomo_pid_file)
        && pid_is_alive(pid)
    {
        terminate_pid(pid);
    }

    let _ = fs::remove_file(&layout.daemon_pid_file);
    let _ = fs::remove_file(&layout.mihomo_pid_file);
    Ok(())
}

/// Spawn `mihorod serve` as a detached background process.
///
/// The launcher exits immediately; the daemon lives in its own (hidden)
/// process group. `CREATE_BREAKAWAY_FROM_JOB` lets the daemon escape a job
/// imposed by an interactive shell so it can set up its own Job Object.
pub fn spawn_detached(mihorod_path: &Path, config_path: &str) -> Result<()> {
    let spawn = |breakaway: bool| {
        let mut flags = DETACHED_PROCESS | CREATE_NEW_PROCESS_GROUP;
        if breakaway {
            flags |= CREATE_BREAKAWAY_FROM_JOB;
        }
        Command::new(mihorod_path)
            .arg("serve")
            .arg("--config")
            .arg(config_path)
            .creation_flags(flags)
            .spawn()
    };

    spawn(true)
        .or_else(|_| spawn(false))
        .context("failed to spawn detached mihorod daemon")?;
    Ok(())
}

/// Start the daemon if it is not already running (idempotent).
pub fn start(mihorod_path: &Path, config_path: &str) -> Result<()> {
    if is_running() {
        return Ok(());
    }
    if !mihorod_path.exists() {
        bail!(
            "mihorod daemon not found at {} - reinstall mihoro so `mihorod.exe` sits next to `mihoro.exe`",
            mihorod_path.display()
        );
    }
    spawn_detached(mihorod_path, config_path)
}

/// Restart the daemon (stop, then start).
pub fn restart(mihorod_path: &Path, config_path: &str) -> Result<()> {
    let _ = stop();
    start(mihorod_path, config_path)
}

// ---------------------------------------------------------------------------
// Autostart entry (HKCU Run key)
// ---------------------------------------------------------------------------

const RUN_KEY_PATH: &str = r"Software\Microsoft\Windows\CurrentVersion\Run";

/// Resolve the path of the `mihorod` daemon binary, expected to sit next to
/// the running `mihoro` executable.
pub fn mihorod_path() -> Result<PathBuf> {
    let exe = std::env::current_exe()?;
    let dir = exe
        .parent()
        .context("failed to resolve the mihoro executable directory")?;
    Ok(dir.join("mihorod.exe"))
}

/// The autostart command registered in the Run key for a given daemon path.
pub fn autostart_command(mihorod_path: &Path, config_path: &str) -> String {
    format!(
        "\"{}\" serve --config \"{}\"",
        mihorod_path.display(),
        config_path
    )
}

/// The current autostart command, if an entry exists.
pub fn autostart_value(value_name: &str) -> Option<String> {
    windows_registry::CURRENT_USER
        .open(RUN_KEY_PATH)
        .and_then(|key| key.get_string(value_name))
        .ok()
}

/// Whether the autostart entry exists.
pub fn autostart_enabled(value_name: &str) -> bool {
    autostart_value(value_name).is_some()
}

/// Write the autostart entry (idempotent).
pub fn enable_autostart(value_name: &str, command: &str) -> Result<()> {
    windows_registry::CURRENT_USER
        .create(RUN_KEY_PATH)?
        .set_string(value_name, command)?;
    Ok(())
}

/// Remove the autostart entry if present.
pub fn disable_autostart(value_name: &str) -> Result<()> {
    if autostart_enabled(value_name) {
        // `Key::open` requests read access only; removing a value needs write.
        windows_registry::CURRENT_USER
            .options()
            .read()
            .write()
            .open(RUN_KEY_PATH)?
            .remove_value(value_name)?;
    }
    Ok(())
}

// ---------------------------------------------------------------------------
// Log following (`mihoro log`)
// ---------------------------------------------------------------------------

/// Print the last few lines of the mihomo log and keep following it, mirroring
/// `journalctl -f`. Blocks until the caller interrupts the process.
pub fn follow_log() -> Result<()> {
    let layout = DaemonLayout::default();
    if !layout.log_file.exists() {
        bail!(
            "log file not found at {} - is the daemon running?",
            layout.log_file.display()
        );
    }

    // Print the tail, then follow from the end of the file.
    let mut file = File::open(&layout.log_file)?;
    let size = file.metadata()?.len();
    let start = size.saturating_sub(16 * 1024);
    let mut buffer = Vec::new();
    file.seek(SeekFrom::Start(start))?;
    file.read_to_end(&mut buffer)?;
    let contents = String::from_utf8_lossy(&buffer);
    let lines: Vec<&str> = contents
        .lines()
        .skip(usize::from(start > 0)) // skip a possibly-partial first line
        .collect();
    let from = lines.len().saturating_sub(10);
    for line in &lines[from..] {
        println!("{line}");
    }
    let _ = io::Write::flush(&mut io::stdout());

    let mut position = size;
    loop {
        thread::sleep(Duration::from_millis(300));
        let Ok(mut file) = File::open(&layout.log_file) else {
            continue;
        };
        let len = match file.metadata() {
            Ok(meta) => meta.len(),
            Err(_) => continue,
        };
        if len < position {
            // The log was rotated or truncated; restart from the top.
            position = 0;
        }
        if len > position {
            file.seek(SeekFrom::Start(position))?;
            let mut chunk = Vec::new();
            if file.read_to_end(&mut chunk).is_ok() {
                position += chunk.len() as u64;
                print!("{}", String::from_utf8_lossy(&chunk));
                let _ = io::Write::flush(&mut io::stdout());
            }
        }
    }
}

// ---------------------------------------------------------------------------
// The daemon itself (`mihorod serve`)
// ---------------------------------------------------------------------------

/// Entry point of the `mihorod` binary: parse arguments and run forever.
pub fn serve_main() -> Result<()> {
    let mut config_path = String::from(DEFAULT_CONFIG_PATH);
    let mut args = std::env::args().skip(1);
    while let Some(arg) = args.next() {
        match arg.as_str() {
            "serve" | "--help" | "-h" => {}
            "--config" | "-c" => {
                config_path = args
                    .next()
                    .ok_or_else(|| anyhow!("`--config` requires a value"))?;
            }
            other => bail!("unknown argument `{other}`; usage: mihorod serve [--config <path>]"),
        }
    }
    serve(&tilde(&config_path))
}

/// Run the supervision loop. Only returns on fatal setup errors; once mihomo
/// supervision begins, the daemon runs until it is terminated.
pub fn serve(config_path: &str) -> Result<()> {
    let layout = DaemonLayout::default();
    if let Err(err) = fs::create_dir_all(&layout.log_dir) {
        bail!("failed to create daemon state directory: {err}");
    }

    let log: SharedLog = Arc::new(Mutex::new(RotatingLog::new(
        layout.log_file.clone(),
        MAX_LOG_BYTES,
        NUMBER_OF_ROTATED_LOGS,
    )));

    if let Err(err) = run_supervised(config_path, &layout, std::process::id(), &log) {
        log_line(&log, &format!("[mihorod] fatal: {err:#}"));
        return Err(err);
    }
    Ok(())
}

fn run_supervised(
    config_path: &str,
    layout: &DaemonLayout,
    self_pid: u32,
    log: &SharedLog,
) -> Result<()> {
    // Single-instance guard: refuse to run twice for the same user.
    if let Some(pid) = read_pid(&layout.daemon_pid_file)
        && pid != self_pid
        && pid_is_alive(pid)
    {
        bail!("daemon is already running (pid {pid})");
    }
    write_pid(&layout.daemon_pid_file, self_pid)?;
    log_line(log, &format!("[mihorod] daemon started (pid {self_pid})"));

    // Contain ourselves and all future children in a kill-on-close Job Object.
    let job = unsafe { setup_job_object() };
    if let Err(err) = &job {
        log_line(
            log,
            &format!(
                "[mihorod] warning: Job Object setup failed ({err:#}); stopping the daemon may leave mihomo running"
            ),
        );
    }

    let config = crate::config::Config::setup_from(config_path)
        .with_context(|| format!("failed to read mihoro config from `{config_path}`"))?;
    let mihomo_binary_path = tilde(&config.mihomo_binary_path).to_string();
    let mihomo_config_root = tilde(&config.mihomo_config_root).to_string();
    if config.mihomo_binary_path.is_empty() {
        bail!("`mihomo_binary_path` is not set in `{config_path}`");
    }

    // Logon delay: give the session a moment to settle before the first spawn.
    thread::sleep(START_DELAY);

    let mut backoff = INITIAL_BACKOFF;
    loop {
        let started = Instant::now();
        match spawn_mihomo(&mihomo_binary_path, &mihomo_config_root) {
            Ok(mut child) => {
                log_line(
                    log,
                    &format!("[mihorod] mihomo started (pid {})", child.id()),
                );
                let _ = write_pid(&layout.mihomo_pid_file, child.id());
                let exit = wait_with_logging(&mut child, log);
                let _ = fs::remove_file(&layout.mihomo_pid_file);
                log_line(log, &format!("[mihorod] mihomo exited ({exit})"));
            }
            Err(err) => {
                log_line(log, &format!("[mihorod] failed to spawn mihomo: {err:#}"));
            }
        }

        if started.elapsed() >= STABLE_AFTER {
            backoff = INITIAL_BACKOFF;
        }
        log_line(
            log,
            &format!(
                "[mihorod] restarting mihomo in {:.1}s",
                backoff.as_secs_f64()
            ),
        );
        thread::sleep(backoff);
        backoff = (backoff * 2).min(MAX_BACKOFF);
    }
}

fn spawn_mihomo(binary_path: &str, config_root: &str) -> Result<Child> {
    Command::new(binary_path)
        .arg("-d")
        .arg(config_root)
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .creation_flags(CREATE_NO_WINDOW)
        .spawn()
        .with_context(|| format!("failed to spawn `{binary_path} -d {config_root}`"))
}

/// Wait for the mihomo child while streaming its stdout/stderr into the log.
fn wait_with_logging(child: &mut Child, log: &SharedLog) -> String {
    let mut readers = Vec::new();
    let streams: Vec<Option<Box<dyn Read + Send>>> = vec![
        child
            .stdout
            .take()
            .map(|s| Box::new(s) as Box<dyn Read + Send>),
        child
            .stderr
            .take()
            .map(|s| Box::new(s) as Box<dyn Read + Send>),
    ];
    for stream in streams.into_iter().flatten() {
        let log = Arc::clone(log);
        readers.push(thread::spawn(move || {
            let reader = io::BufReader::new(stream);
            for line in reader.lines().map_while(Result::ok) {
                log_line(&log, &line);
            }
        }));
    }

    let status = match child.wait() {
        Ok(status) => status.to_string(),
        Err(err) => format!("wait failed: {err}"),
    };
    for reader in readers {
        let _ = reader.join();
    }
    status
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_rotating_log_writes_and_rotates() -> Result<()> {
        let dir = std::env::temp_dir().join(format!("mihoro-log-test-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        let log_path = dir.join("test.log");
        let mut log = RotatingLog::new(log_path.clone(), 64, 2);

        for i in 0..40 {
            log.write_line(&format!("line {i} of the test log with some padding"));
        }

        // Current file exists and is within the cap.
        let len = fs::metadata(&log_path)?.len();
        assert!(len <= 64 + 128, "current log too large: {len}");
        // Rotated files exist.
        assert!(log_path.parent().unwrap().join("test.log.1").exists());

        let _ = fs::remove_dir_all(&dir);
        Ok(())
    }

    #[test]
    fn test_pid_is_alive_rejects_zero_and_bogus() {
        assert!(!pid_is_alive(0));
        // A PID that is extremely unlikely to exist.
        assert!(!pid_is_alive(u32::MAX - 1));
    }

    #[test]
    fn test_pid_is_alive_for_own_process() {
        assert!(
            pid_is_alive(std::process::id()),
            "own process must be alive"
        );
    }

    #[test]
    fn test_pid_is_alive_for_spawned_child() {
        let mut child = std::process::Command::new("cmd")
            .args(["/C", "ping", "-n", "5", "127.0.0.1", "> NUL"])
            .spawn()
            .expect("failed to spawn probe child");
        let child_pid = child.id();
        assert!(
            pid_is_alive(child_pid),
            "spawned child {child_pid} should be alive"
        );
        let _ = child.kill();
        let _ = child.wait();
    }

    #[test]
    fn test_status_and_layout_paths() {
        let layout = DaemonLayout::default();
        assert!(layout.state_root.ends_with("mihoro"));
        assert!(layout.log_file.starts_with(&layout.state_root));
        // No daemon has been started by this test run.
        let _ = status();
    }

    #[test]
    fn test_autostart_command_quotes_paths() {
        let command = autostart_command(Path::new("C:\\bin\\mihorod.exe"), "C:\\cfg\\mihoro.toml");
        assert_eq!(
            command,
            "\"C:\\bin\\mihorod.exe\" serve --config \"C:\\cfg\\mihoro.toml\""
        );
    }

    /// Removes the autostart entry when the test ends, success or panic, so a
    /// failing assertion can never leak a Run key value.
    struct AutostartGuard<'a>(&'a str);

    impl Drop for AutostartGuard<'_> {
        fn drop(&mut self) {
            let _ = disable_autostart(self.0);
        }
    }

    #[test]
    fn test_autostart_registry_roundtrip() -> Result<()> {
        // Exercises the real HKCU Run key with a throwaway value name.
        let name = format!("mihoro-it-{}", std::process::id());
        let _ = disable_autostart(&name);
        assert!(!autostart_enabled(&name));
        let _guard = AutostartGuard(&name);

        enable_autostart(&name, "\"C:\\bin\\mihorod.exe\" serve")?;
        assert!(autostart_enabled(&name));
        assert_eq!(
            autostart_value(&name).as_deref(),
            Some("\"C:\\bin\\mihorod.exe\" serve")
        );

        disable_autostart(&name)?;
        assert!(!autostart_enabled(&name));
        Ok(())
    }
}
