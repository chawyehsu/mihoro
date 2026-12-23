//! Windows daemon support.
//!
//! On Windows, mihoro does not register an OS service: instead, `mihorod`
//! is mihoro's own long-running supervisor. It spawns the mihomo child, pipes
//! its stdout/stderr into a rotating log file, restarts it with exponential
//! backoff, and keeps both processes in a Job Object so that terminating the
//! daemon always tears down the child.
//!
//! The durable supervision definition is a rendered file in the daemon state
//! directory (`daemon.toml`, see [`DaemonDefinition`]): written only by
//! registration (`mihoro init`), it pins the mihomo binary path, config root,
//! and service name - the Windows analog of a systemd unit or launchd plist.
//! The HKCU Run-key autostart entry is a constant trigger (`mihorod serve`)
//! that launches the daemon, which loads the definition at startup. Control
//! verbs (`start`, `restart`, and the self-upgrade restore) never take
//! supervision inputs from the invoking CLI's config path.
//!
//! Coordination with `mihoro` happens through PID files under
//! `~/.local/state/mihoro` - no sockets, no named pipes.

use std::fs::{self, File};
use std::io::{self, BufRead, Read, Seek, SeekFrom, Write};
use std::os::windows::io::AsRawHandle;
use std::os::windows::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::{Duration, Instant};

use anyhow::{Context, Result, anyhow, bail};
use serde::{Deserialize, Serialize};
use shellexpand::tilde;
use windows_sys::Win32::Foundation::{
    CloseHandle, ERROR_ALREADY_EXISTS, ERROR_INVALID_PARAMETER, FILETIME, GetLastError, HANDLE,
    HANDLE_FLAG_INHERIT, INVALID_HANDLE_VALUE, SetHandleInformation, WAIT_OBJECT_0, WAIT_TIMEOUT,
};
use windows_sys::Win32::System::Console::{
    GetStdHandle, STD_ERROR_HANDLE, STD_INPUT_HANDLE, STD_OUTPUT_HANDLE,
};
use windows_sys::Win32::System::JobObjects::{
    AssignProcessToJobObject, CreateJobObjectW, JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE,
    JOBOBJECT_EXTENDED_LIMIT_INFORMATION, JobObjectExtendedLimitInformation,
    SetInformationJobObject,
};
use windows_sys::Win32::System::Threading::{
    CREATE_BREAKAWAY_FROM_JOB, CREATE_NEW_PROCESS_GROUP, CREATE_NO_WINDOW, CreateMutexW,
    DETACHED_PROCESS, GetCurrentProcess, GetProcessTimes, OpenProcess,
    PROCESS_QUERY_LIMITED_INFORMATION, PROCESS_TERMINATE, TerminateProcess, WaitForSingleObject,
};

/// The daemon state root, shared by `mihoro` and `mihorod`.
pub const DAEMON_STATE_ROOT: &str = "~/.local/state/mihoro";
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

/// A persisted PID plus the creation time of the process it was recorded for.
///
/// Windows recycles PIDs aggressively and PID files survive crashes and
/// reboots, so a bare aliveness check cannot be trusted: acting on a recycled
/// PID would let `stop` or `restart` terminate an unrelated process. The
/// creation time disambiguates a recycled PID from the original process.
#[derive(Debug, Clone, PartialEq, Eq)]
struct PidRecord {
    pid: u32,
    /// Process creation time as FILETIME (100ns ticks since 1601-01-01).
    creation_time: u64,
}

/// Read a PID record: `<pid> <creation_time>`.
fn read_pid(path: &Path) -> Option<PidRecord> {
    let text = fs::read_to_string(path).ok()?;
    let mut fields = text.split_whitespace();
    let pid = fields.next()?.parse().ok()?;
    let creation_time = fields.next()?.parse().ok()?;
    Some(PidRecord { pid, creation_time })
}

fn write_pid(path: &Path, pid: u32, creation_time: u64) -> Result<()> {
    fs::write(path, format!("{pid} {creation_time}"))?;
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

/// The FILETIME creation time of the process behind `handle`, if readable.
fn process_creation_time(handle: HANDLE) -> Option<u64> {
    unsafe {
        let mut creation = FILETIME {
            dwLowDateTime: 0,
            dwHighDateTime: 0,
        };
        let mut exit = FILETIME {
            dwLowDateTime: 0,
            dwHighDateTime: 0,
        };
        let mut kernel = FILETIME {
            dwLowDateTime: 0,
            dwHighDateTime: 0,
        };
        let mut user = FILETIME {
            dwLowDateTime: 0,
            dwHighDateTime: 0,
        };
        if GetProcessTimes(handle, &mut creation, &mut exit, &mut kernel, &mut user) == 0 {
            return None;
        }
        Some(((creation.dwHighDateTime as u64) << 32) | creation.dwLowDateTime as u64)
    }
}

/// Whether the process behind `handle` is positively identified as the
/// process recorded in `record`.
fn handle_matches_record(handle: HANDLE, record: &PidRecord) -> bool {
    process_creation_time(handle) == Some(record.creation_time)
}

/// Whether the process a PID record points at is alive and is the *same*
/// process that was recorded - not a later reuse of the PID by Windows.
fn record_is_alive(record: &PidRecord) -> bool {
    if record.pid == 0 {
        return false;
    }
    unsafe {
        let handle = OpenProcess(
            PROCESS_QUERY_LIMITED_INFORMATION | SYNCHRONIZE,
            0,
            record.pid,
        );
        if handle.is_null() {
            return false;
        }
        let alive = WaitForSingleObject(handle, 0) == WAIT_TIMEOUT;
        let identified = alive && handle_matches_record(handle, record);
        CloseHandle(handle);
        identified
    }
}

/// Terminate the process a PID record points at, if it is still alive.
///
/// Validation and termination share one process handle, so the identity check
/// and `TerminateProcess` cannot act on different processes even if the PID
/// were reused in between. Succeeds when the recorded process is already gone
/// (including the stale-record case where its PID was recycled); fails when a
/// live, matching process could not be terminated, could not be opened, or
/// did not exit within the post-termination wait window, so the still-running
/// process stays tracked instead of being silently dropped.
fn terminate_record(record: &PidRecord) -> Result<()> {
    unsafe {
        let handle = OpenProcess(
            PROCESS_QUERY_LIMITED_INFORMATION | PROCESS_TERMINATE | SYNCHRONIZE,
            0,
            record.pid,
        );
        if handle.is_null() {
            // Only a PID that no longer exists is fine to treat as stopped;
            // any other open failure (e.g. access denied on a live process)
            // must fail loudly so the records are kept and the still-running
            // process stays tracked.
            let err = io::Error::last_os_error();
            if err.raw_os_error() == Some(ERROR_INVALID_PARAMETER as i32) {
                return Ok(());
            }
            // A recycled PID may deny PROCESS_TERMINATE while still allowing
            // queries: validate identity with a query-only handle before
            // failing, so a stale record cannot wedge stop/restart forever.
            let query = OpenProcess(
                PROCESS_QUERY_LIMITED_INFORMATION | SYNCHRONIZE,
                0,
                record.pid,
            );
            if !query.is_null() {
                let identified = WaitForSingleObject(query, 0) == WAIT_TIMEOUT
                    && handle_matches_record(query, record);
                CloseHandle(query);
                if !identified {
                    return Ok(()); // stale record: the recorded process is gone
                }
            }
            bail!("failed to open process {}: {err}", record.pid);
        }
        let result: Result<()> = (|| {
            if WaitForSingleObject(handle, 0) != WAIT_TIMEOUT {
                return Ok(()); // already exited
            }
            if !handle_matches_record(handle, record) {
                // The PID was recycled by an unrelated process (or cannot be
                // positively identified as ours): the recorded process is long
                // gone, and terminating would kill an innocent one.
                return Ok(());
            }
            if TerminateProcess(handle, 1) == 0 {
                bail!("failed to terminate process {} (access denied)", record.pid);
            }
            // Wait for exit: a process that survives termination (e.g. stuck
            // in an unkillable kernel wait) must fail the stop and keep its
            // records instead of being dropped as stopped while it may still
            // hold files or ports.
            if WaitForSingleObject(handle, 5000) != WAIT_OBJECT_0 {
                bail!("process {} did not exit after termination", record.pid);
            }
            Ok(())
        })();
        CloseHandle(handle);
        result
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

/// The single-instance mutex name for a daemon state root: the guard's scope
/// is exactly the state directory it protects, so accounts with separate home
/// directories (e.g. a local and a domain account with the same username)
/// never share a guard. A stable hash keeps the name free of reserved
/// characters and of fixed-size limits.
fn single_instance_mutex_name(state_root: &Path) -> String {
    // FNV-1a 64-bit.
    let mut hash: u64 = 0xcbf2_9ce4_8422_2325;
    for byte in state_root.to_string_lossy().as_bytes() {
        hash ^= u64::from(*byte);
        hash = hash.wrapping_mul(0x0000_0100_0000_01b3);
    }
    format!(r"Global\mihorod-single-instance-{hash:016x}")
}

/// Outcome of the single-instance mutex acquisition.
enum SingleInstance {
    /// Ownership acquired; the handle must be held for the daemon's lifetime.
    Acquired(HANDLE),
    /// Another daemon already owns the mutex and is running.
    AlreadyRunning,
}

/// Acquire a named single-instance mutex.
///
/// The mutex makes the "check alive, then publish pid" sequence atomic:
/// without it, two concurrent starts (e.g. logon autostart racing a manual
/// `mihoro start`) can both pass the check, overwrite the pid file, and
/// supervise competing mihomo processes - one of them invisible to `stop`.
/// The handle is held for the daemon's lifetime; the kernel releases it when
/// the process exits. Names in the `Global\` namespace are machine-wide, so
/// the caller scopes the name (see [`single_instance_mutex_name`]).
///
/// Actual acquisition failures (e.g. access denied) are errors, distinct from
/// the "another instance is running" outcome, so callers never mistake a
/// broken guard for a clean no-op.
fn acquire_single_instance_mutex(name: &str) -> Result<SingleInstance> {
    let wide: Vec<u16> = name.encode_utf16().chain(std::iter::once(0)).collect();
    unsafe {
        let handle = CreateMutexW(std::ptr::null(), 0, wide.as_ptr());
        if handle.is_null() {
            bail!("CreateMutexW failed");
        }
        if GetLastError() == ERROR_ALREADY_EXISTS {
            CloseHandle(handle);
            return Ok(SingleInstance::AlreadyRunning);
        }
        Ok(SingleInstance::Acquired(handle))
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
    let daemon_record = read_pid(&layout.daemon_pid_file);
    let mihomo_record = read_pid(&layout.mihomo_pid_file);
    DaemonStatus {
        daemon_alive: daemon_record.as_ref().is_some_and(record_is_alive),
        mihomo_alive: mihomo_record.as_ref().is_some_and(record_is_alive),
        daemon_pid: daemon_record.map(|record| record.pid),
        mihomo_pid: mihomo_record.map(|record| record.pid),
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
    status_exit_code(&status)
}

/// systemctl-style exit code for a status snapshot: 0 when running, 3
/// (inactive) when not.
fn status_exit_code(status: &DaemonStatus) -> u32 {
    if status.daemon_alive { 0 } else { 3 }
}

/// Stop the daemon and its mihomo child.
///
/// Terminating the daemon is normally enough (Job Object `KILL_ON_JOB_CLOSE`),
/// but the child PID is terminated too as a belt-and-braces measure, and stale
/// PID files are always cleaned up. Idempotent: stopping a stopped daemon is a
/// no-op, mirroring `systemctl --user stop` on an inactive unit.
pub fn stop() -> Result<()> {
    let layout = DaemonLayout::default();

    // Terminating the daemon is normally enough (Job Object `KILL_ON_JOB_CLOSE`),
    // but the child PID is terminated too as a belt-and-braces measure.
    let records = [
        read_pid(&layout.daemon_pid_file),
        read_pid(&layout.mihomo_pid_file),
    ];
    for record in records.iter().flatten() {
        // Fail loudly when a live process could not be terminated: silently
        // dropping the records would hide a still-running daemon from later
        // control operations, and upgrades would race a locked executable.
        terminate_record(record)?;
    }

    let _ = fs::remove_file(&layout.daemon_pid_file);
    let _ = fs::remove_file(&layout.mihomo_pid_file);
    Ok(())
}

/// How long `start` waits for the spawned daemon to publish its PID file.
const READY_TIMEOUT: Duration = Duration::from_secs(5);
const READY_POLL_INTERVAL: Duration = Duration::from_millis(100);

/// Clear the inherit flag on the launcher's std handles. `CreateProcessW`
/// duplicates every inheritable handle into the child, so a daemon spawned by
/// `mihoro start` would otherwise keep the launcher's stdio pipes open: a
/// caller capturing the output of `mihoro start` waits for EOF until the
/// daemon exits, not just until the launcher does.
fn detach_stdio_handles() {
    unsafe {
        for slot in [STD_INPUT_HANDLE, STD_OUTPUT_HANDLE, STD_ERROR_HANDLE] {
            let handle = GetStdHandle(slot);
            if !handle.is_null() && handle != INVALID_HANDLE_VALUE {
                SetHandleInformation(handle, HANDLE_FLAG_INHERIT, 0);
            }
        }
    }
}

/// Spawn `mihorod serve` as a detached background process and return the child.
///
/// The daemon lives in its own (hidden) process group with no stdio. `CREATE_BREAKAWAY_FROM_JOB`
/// lets it escape a job imposed by an interactive shell so it can set up its
/// own Job Object.
fn spawn_detached(mihorod_path: &Path) -> Result<Child> {
    detach_stdio_handles();
    let spawn = |breakaway: bool| {
        let mut flags = DETACHED_PROCESS | CREATE_NEW_PROCESS_GROUP;
        if breakaway {
            flags |= CREATE_BREAKAWAY_FROM_JOB;
        }
        // The trigger is bare: every supervision input comes from the
        // rendered definition the daemon loads at startup.
        Command::new(mihorod_path)
            .arg("serve")
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .creation_flags(flags)
            .spawn()
    };

    spawn(true)
        .or_else(|_| spawn(false))
        .context("failed to spawn detached mihorod daemon")
}

/// Wait for the spawned daemon to publish its PID file, so `start` only
/// reports success once the daemon is actually supervising (and an immediate
/// `stop` can find it). A clean child exit means another daemon instance
/// already holds the single-instance lock - an idempotent no-op start. On
/// timeout the spawned daemon is terminated and reaped before failing, so no
/// untracked process survives the failed start.
fn wait_for_daemon_ready(mut child: Child) -> Result<()> {
    let layout = DaemonLayout::default();
    let deadline = Instant::now() + READY_TIMEOUT;
    loop {
        if let Ok(Some(status)) = child.try_wait() {
            if status.success() {
                return Ok(());
            }
            bail!("daemon exited during startup ({status}); check `mihoro log`");
        }
        if let Some(record) = read_pid(&layout.daemon_pid_file)
            && record.pid == child.id()
            && record_is_alive(&record)
        {
            return Ok(());
        }
        if Instant::now() >= deadline {
            // Make sure the spawn does not survive as an untracked process:
            // dropping Child leaves it running, it would publish its PID
            // later, and a `stop` in between would find nothing and report
            // success while the delayed daemon still starts the proxy.
            let _ = child.kill();
            let _ = child.wait();
            bail!(
                "daemon did not report readiness within {}s; check `mihoro log`",
                READY_TIMEOUT.as_secs()
            );
        }
        thread::sleep(READY_POLL_INTERVAL);
    }
}

/// Start the daemon if it is not already running (idempotent).
///
/// The daemon loads its supervision inputs from the rendered definition at
/// startup; the caller passes no configuration.
pub fn start(mihorod_path: &Path) -> Result<()> {
    if is_running() {
        return Ok(());
    }
    if !mihorod_path.exists() {
        bail!(
            "mihorod daemon not found at {} - reinstall mihoro so `mihorod.exe` sits next to `mihoro.exe`",
            mihorod_path.display()
        );
    }
    let child = spawn_detached(mihorod_path)?;
    wait_for_daemon_ready(child)
}

/// Restart the daemon (stop, then start).
///
/// A failed stop propagates: if termination was denied, silently starting on
/// top would either be refused by the single-instance lock or leave two
/// supervisors competing.
pub fn restart(mihorod_path: &Path) -> Result<()> {
    stop()?;
    start(mihorod_path)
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

/// The autostart command registered in the Run key: a constant trigger. The
/// entry only launches `mihorod serve`, which loads the rendered definition
/// from the state directory - the analog of launchd bootstrap naming a plist
/// rather than carrying the program arguments itself.
pub fn autostart_command(mihorod_path: &Path) -> String {
    format!("\"{}\" serve", mihorod_path.display())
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

/// Names of Run-key entries whose command launches `mihorod serve`: the
/// registrations mihoro owns. The command shape doubles as the ownership
/// check for the single-registration rule. A missing Run key (a fresh
/// profile) reads as no registrations.
pub fn registered_mihorod_services() -> Result<Vec<String>> {
    // HRESULT_FROM_WIN32(ERROR_FILE_NOT_FOUND): `open` fails with this when
    // the Run key does not exist yet, which must read as "no registrations"
    // rather than an error - `enable_autostart` creates the key on write.
    const HRESULT_FILE_NOT_FOUND: i32 = 0x8007_0002_u32 as i32;

    let key = match windows_registry::CURRENT_USER.open(RUN_KEY_PATH) {
        Ok(key) => key,
        Err(err) if err.code().0 == HRESULT_FILE_NOT_FOUND => return Ok(Vec::new()),
        Err(err) => return Err(err.into()),
    };
    let mut services = Vec::new();
    for (name, value) in key.values()? {
        // Non-string values cannot be mihorod commands.
        let Ok(command) = String::try_from(value) else {
            continue;
        };
        let lowered = command.trim_end().to_lowercase();
        if lowered.contains("mihorod.exe") && lowered.ends_with(" serve") {
            services.push(name);
        }
    }
    Ok(services)
}

/// Enforce single registration: the daemon definition is singular, so a
/// second mihoro registration under a different service name would silently
/// fight over it. Refuses to register while another name owns the daemon.
pub fn ensure_single_registration(service_name: &str, registered: &[String]) -> Result<()> {
    let foreign: Vec<&str> = registered
        .iter()
        .map(String::as_str)
        .filter(|name| *name != service_name)
        .collect();
    if !foreign.is_empty() {
        bail!(
            "another mihoro registration exists ({}) - uninstall it first before registering `{service_name}`",
            foreign.join(", ")
        );
    }
    Ok(())
}

// ---------------------------------------------------------------------------
// Daemon definition (the rendered supervision definition)
// ---------------------------------------------------------------------------

/// The durable rendered supervision definition: what `mihorod` loads at
/// startup, the Windows analog of a systemd unit or launchd plist. Written
/// only by registration (`ensure_service` during `mihoro init`), from the
/// same values Unix renders into the unit file. Paths are stored absolute.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DaemonDefinition {
    pub service_name: String,
    pub mihomo_binary_path: String,
    pub mihomo_config_root: String,
}

/// The fixed location of the daemon definition, derived from the daemon state
/// root - the entire CLI↔daemon contract is this one file at this one path.
pub fn definition_path() -> PathBuf {
    DaemonLayout::default().state_root.join("daemon.toml")
}

/// Parse a definition from raw TOML. Unknown fields are ignored for forward
/// tolerance; missing required fields error naturally.
fn parse_definition(raw: &str) -> Result<DaemonDefinition> {
    toml::from_str(raw).map_err(|err| {
        anyhow!("outdated or corrupt daemon definition - run `mihoro init` to re-register ({err})")
    })
}

/// Validate the rendered supervision inputs.
fn validate_definition(definition: &DaemonDefinition) -> Result<()> {
    if definition.mihomo_binary_path.is_empty() {
        bail!("`mihomo_binary_path` is empty");
    }
    if !Path::new(&definition.mihomo_binary_path).is_file() {
        bail!(
            "mihomo binary not found at `{}`",
            definition.mihomo_binary_path
        );
    }
    if definition.mihomo_config_root.is_empty() {
        bail!("`mihomo_config_root` is empty");
    }
    Ok(())
}

/// Load and validate the definition file at `path`.
fn load_definition(path: &Path) -> Result<DaemonDefinition> {
    let raw = fs::read_to_string(path)
        .with_context(|| format!("failed to read the daemon definition at {}", path.display()))?;
    let definition = parse_definition(&raw).map_err(|err| {
        err.context(format!(
            "outdated or corrupt daemon definition at {} - run `mihoro init` to re-register",
            path.display()
        ))
    })?;
    validate_definition(&definition).with_context(|| {
        format!(
            "outdated or corrupt daemon definition at {} - run `mihoro init` to re-register",
            path.display()
        )
    })?;
    Ok(definition)
}

/// Load the daemon definition the daemon supervises from.
pub fn read_definition() -> Result<DaemonDefinition> {
    read_definition_from(&definition_path())
}

fn read_definition_from(path: &Path) -> Result<DaemonDefinition> {
    if !path.exists() {
        bail!(
            "no daemon definition at {} - run `mihoro init` first",
            path.display()
        );
    }
    load_definition(path)
}

/// Render the daemon definition, skipping the write when an existing file
/// already parses to an equal definition - mirroring the Unix unit-file
/// "unchanged → skip" behavior. Returns whether the file was (re)written.
pub fn write_definition(definition: &DaemonDefinition) -> Result<bool> {
    write_definition_to(&definition_path(), definition)
}

fn write_definition_to(path: &Path, definition: &DaemonDefinition) -> Result<bool> {
    // A missing, unreadable, or unparseable file is (re)rendered; only a
    // parseable, equal definition counts as unchanged.
    if let Ok(raw) = fs::read_to_string(path)
        && let Ok(existing) = parse_definition(&raw)
        && existing == *definition
    {
        return Ok(false);
    }
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent)?;
    }
    fs::write(path, toml::to_string_pretty(definition)?)?;
    Ok(true)
}

/// Remove the daemon definition if present (uninstall).
pub fn remove_definition() -> Result<()> {
    let path = definition_path();
    if path.exists() {
        fs::remove_file(&path)?;
    }
    Ok(())
}

/// Verify a loaded definition supervises the requested service: the
/// definition is singular, so a name mismatch means it was rendered from a
/// different mihoro config than the one this invocation loaded.
pub fn ensure_definition_matches(definition: &DaemonDefinition, service_name: &str) -> Result<()> {
    if definition.service_name != service_name {
        bail!(
            "the daemon definition belongs to service `{}` - manage it with that config, or re-run `mihoro init` with this one to switch",
            definition.service_name
        );
    }
    Ok(())
}

/// Load the registered definition without validating its supervision
/// inputs, for the ownership check during uninstall: cleanup must stay
/// possible when the registered binary is already gone, and a definition
/// that is missing or no longer parses cannot be attributed to any owner.
pub fn try_read_definition() -> Option<DaemonDefinition> {
    try_read_definition_from(&definition_path())
}

fn try_read_definition_from(path: &Path) -> Option<DaemonDefinition> {
    let raw = fs::read_to_string(path).ok()?;
    parse_definition(&raw).ok()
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

/// Parse `mihorod` arguments, returning whether help was requested.
///
/// The `serve` verb is optional and `--help`/`-h` print usage; there is
/// nothing else. The entire CLI↔daemon contract is the definition file at a
/// fixed path, so no argument may carry supervision inputs - without a
/// definition the daemon must not guess.
fn parse_serve_args(args: impl Iterator<Item = String>) -> Result<bool> {
    let mut help = false;
    for arg in args {
        match arg.as_str() {
            "serve" => {}
            "--help" | "-h" => help = true,
            other => bail!("unknown argument `{other}`; usage: mihorod serve"),
        }
    }
    Ok(help)
}

/// Entry point of the `mihorod` binary: parse arguments and run forever.
pub fn serve_main() -> Result<()> {
    let help = match parse_serve_args(std::env::args().skip(1)) {
        Ok(help) => help,
        Err(err) => {
            // Best effort only: a bad invocation fails at logon with no
            // console attached, so leave a trace in the daemon log.
            let layout = DaemonLayout::default();
            let mut log = RotatingLog::new(layout.log_file, MAX_LOG_BYTES, NUMBER_OF_ROTATED_LOGS);
            log.write_line(&format!("[mihorod] fatal: {err:#}"));
            return Err(err);
        }
    };
    if help {
        // The daemon binary is GUI-subsystem: launched without a console,
        // stdout writes fail, so ignore errors instead of panicking.
        let usage = "mihorod - mihoro's Windows daemon supervisor\n\n\
                     Usage: mihorod serve\n\n\
                     Options:\n\
                       -h, --help  Print this help and exit\n";
        let _ = write!(io::stdout(), "{usage}");
        return Ok(());
    }
    serve()
}

/// Run the supervision loop. Only returns on fatal setup errors; once mihomo
/// supervision begins, the daemon runs until it is terminated.
pub fn serve() -> Result<()> {
    let layout = DaemonLayout::default();
    if let Err(err) = fs::create_dir_all(&layout.log_dir) {
        bail!("failed to create daemon state directory: {err}");
    }

    let log: SharedLog = Arc::new(Mutex::new(RotatingLog::new(
        layout.log_file.clone(),
        MAX_LOG_BYTES,
        NUMBER_OF_ROTATED_LOGS,
    )));

    if let Err(err) = run_supervised(&layout, &log) {
        log_line(&log, &format!("[mihorod] fatal: {err:#}"));
        return Err(err);
    }
    Ok(())
}

fn run_supervised(layout: &DaemonLayout, log: &SharedLog) -> Result<()> {
    let self_pid = std::process::id();
    // Single-instance guard: the named mutex makes start-and-publish atomic.
    // The handle binding must live for the daemon's lifetime (the loop below
    // never returns), releasing the mutex only when the process exits.
    let mutex_name = single_instance_mutex_name(&layout.state_root);
    let _single_instance = match acquire_single_instance_mutex(&mutex_name)? {
        SingleInstance::Acquired(handle) => handle,
        SingleInstance::AlreadyRunning => {
            // Another daemon already holds the lock. Exit cleanly so a racing
            // `mihoro start` treats this as an idempotent no-op start.
            log_line(log, "[mihorod] another daemon instance is running; exiting");
            std::process::exit(0);
        }
    };

    // Load the rendered definition BEFORE publishing our PID: readiness
    // (polled by `mihoro start`) must mean the daemon is actually about to
    // supervise, not merely that a process spawned and is about to fail on a
    // missing binary. The definition is the daemon's only input.
    let definition = read_definition()?;
    let mihomo_binary_path = definition.mihomo_binary_path;
    let mihomo_config_root = definition.mihomo_config_root;

    // Contain ourselves and all future children in a kill-on-close Job Object.
    // A failure here is fatal: without the job, terminating the daemon no
    // longer tears down the mihomo child, breaking the containment contract
    // this daemon exists for (an orphaned proxy would keep the ports). The
    // handle must stay open for the daemon's lifetime, or the kernel closes
    // the job.
    let _job =
        unsafe { setup_job_object() }.map_err(|err| anyhow!("Job Object setup failed: {err:#}"))?;

    // Publish our PID now that startup validation has succeeded.
    // Belt-and-braces against a stale pid file from a crashed previous daemon.
    if let Some(record) = read_pid(&layout.daemon_pid_file)
        && record_is_alive(&record)
    {
        bail!("daemon is already running (pid {})", record.pid);
    }
    let self_creation_time = process_creation_time(unsafe { GetCurrentProcess() })
        .context("failed to identify the daemon process")?;
    write_pid(&layout.daemon_pid_file, self_pid, self_creation_time)?;
    log_line(log, &format!("[mihorod] daemon started (pid {self_pid})"));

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
                if let Some(creation_time) = process_creation_time(child.as_raw_handle()) {
                    let _ = write_pid(&layout.mihomo_pid_file, child.id(), creation_time);
                }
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
    fn test_parse_serve_args_handles_help_flags() -> Result<()> {
        let args = || ["serve", "--help"].iter().map(|s| s.to_string());
        assert!(parse_serve_args(args())?);

        assert!(parse_serve_args(["-h"].iter().map(|s| s.to_string()))?);

        // The `serve` verb is optional, and bare argv is fine.
        assert!(!parse_serve_args(["serve"].iter().map(|s| s.to_string()))?);
        assert!(!parse_serve_args(std::iter::empty::<String>())?);
        Ok(())
    }

    /// The parser accepts nothing beyond the `serve` verb and `--help`: the
    /// entire CLI↔daemon contract is the definition file, so no argument may
    /// carry supervision inputs.
    #[test]
    fn test_parse_serve_args_rejects_every_other_argument() {
        for argv in [
            vec!["serve", "--config", "mihoro.toml"],
            vec!["serve", "--mihomo-binary", "mihomo.exe"],
            vec!["--bogus"],
        ] {
            let err = parse_serve_args(argv.iter().map(|s| s.to_string())).unwrap_err();
            assert!(
                err.to_string().contains("unknown argument"),
                "unexpected error: {err:#}"
            );
        }
    }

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

    /// A second acquisition while the first handle is held must report
    /// "already running" rather than succeeding or failing: that is what
    /// makes concurrent daemon starts single-instance. Uses a throwaway
    /// mutex name so the test neither collides with the production guard nor
    /// reserves it for the test process lifetime.
    #[test]
    fn test_single_instance_mutex_rejects_second_acquisition() -> Result<()> {
        let name = format!("Global\\mihoro-test-single-instance-{}", std::process::id());
        let first = acquire_single_instance_mutex(&name)?;
        assert!(matches!(first, SingleInstance::Acquired(_)));
        let second = acquire_single_instance_mutex(&name)?;
        assert!(matches!(second, SingleInstance::AlreadyRunning));
        Ok(())
    }

    /// The mutex name must be stable for a state root and distinct for
    /// different ones: accounts with separate home directories (including a
    /// local and a domain account with the same username) get independent
    /// guards.
    #[test]
    fn test_single_instance_mutex_name_scopes_to_state_root() {
        let a = single_instance_mutex_name(Path::new(r"C:\Users\joe\.local\state\mihoro"));
        let b = single_instance_mutex_name(Path::new(r"C:\Users\joe\.local\state\mihoro"));
        let other = single_instance_mutex_name(Path::new(r"C:\Users\PC1\joe\.local\state\mihoro"));
        assert_eq!(a, b);
        assert_ne!(a, other);
        assert!(a.starts_with(r"Global\mihorod-single-instance-"));
        let hash_part = a.trim_start_matches(r"Global\mihorod-single-instance-");
        assert_eq!(hash_part.len(), 16);
        assert!(hash_part.chars().all(|c| c.is_ascii_hexdigit()));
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
    fn test_pid_record_roundtrip() -> Result<()> {
        let dir = std::env::temp_dir().join(format!("mihoro-pid-test-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir)?;
        let path = dir.join("daemon.pid");

        write_pid(&path, 4242, 1337)?;
        assert_eq!(
            read_pid(&path),
            Some(PidRecord {
                pid: 4242,
                creation_time: 1337,
            })
        );
        // A bare PID has no creation-time identity and is stale.
        fs::write(&path, "4242")?;
        assert_eq!(read_pid(&path), None);

        let _ = fs::remove_dir_all(&dir);
        Ok(())
    }

    /// PID reuse protection: our own PID recorded with a different creation
    /// time (as if recycled) must not validate as alive, while the same PID
    /// recorded with the real creation time does.
    #[test]
    fn test_record_is_alive_validates_creation_time() {
        let own_pid = std::process::id();
        let own_creation = process_creation_time(unsafe { GetCurrentProcess() });

        assert!(record_is_alive(&PidRecord {
            pid: own_pid,
            creation_time: own_creation.expect("own process creation time"),
        }));
        assert!(!record_is_alive(&PidRecord {
            pid: own_pid,
            creation_time: 0,
        }));
    }

    /// A stale record whose PID was recycled by a live process must terminate
    /// as a no-op: the recorded process is long gone, and terminating would
    /// kill an unrelated one.
    #[test]
    fn test_terminate_record_leaves_recycled_pid_alone() -> Result<()> {
        let mut child = std::process::Command::new("cmd")
            .args(["/C", "ping", "-n", "5", "127.0.0.1", "> NUL"])
            .spawn()
            .expect("failed to spawn probe child");
        let recycled = PidRecord {
            pid: child.id(),
            creation_time: 0,
        };
        terminate_record(&recycled)?;
        assert!(
            pid_is_alive(child.id()),
            "a recycled-pid record must not terminate the live process"
        );
        let _ = child.kill();
        let _ = child.wait();
        Ok(())
    }

    /// A PID that no longer exists (nothing to open) is already stopped: a
    /// non-existent PID must not fail the stop.
    #[test]
    fn test_terminate_record_succeeds_for_nonexistent_pid() {
        let record = PidRecord {
            pid: u32::MAX - 1,
            creation_time: 0,
        };
        terminate_record(&record).expect("a nonexistent pid is already stopped");
    }

    #[test]
    fn test_status_and_layout_paths() {
        let layout = DaemonLayout::default();
        assert!(layout.state_root.ends_with("mihoro"));
        assert!(layout.log_file.starts_with(&layout.state_root));
        // No daemon has been started by this test run.
        let _ = status();
    }

    /// A stopped daemon must map to systemctl's inactive exit code, not to
    /// plain success.
    #[test]
    fn test_status_exit_code_mapping() {
        let running = DaemonStatus {
            daemon_alive: true,
            mihomo_alive: true,
            daemon_pid: Some(1),
            mihomo_pid: Some(2),
        };
        assert_eq!(status_exit_code(&running), 0);

        let stopped = DaemonStatus {
            daemon_alive: false,
            mihomo_alive: false,
            daemon_pid: None,
            mihomo_pid: None,
        };
        assert_eq!(status_exit_code(&stopped), 3);
    }

    #[test]
    fn test_autostart_command_is_a_constant_trigger() {
        let command = autostart_command(Path::new("C:\\Program Files\\mihoro\\mihorod.exe"));
        assert_eq!(command, "\"C:\\Program Files\\mihoro\\mihorod.exe\" serve");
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

    /// A mihoro registration is recognized by its constant command shape: a
    /// foreign command must never be mistaken for one, whatever its name.
    #[test]
    fn test_registered_mihorod_services_filters_by_command_shape() -> Result<()> {
        let prefix = format!("mihoro-svc-{}", std::process::id());
        let mihorod_name = format!("{prefix}-mihorod");
        let foreign_name = format!("{prefix}-foreign");
        let _ = disable_autostart(&mihorod_name);
        let _ = disable_autostart(&foreign_name);
        let _guard = AutostartGuard(&mihorod_name);
        let _foreign_guard = AutostartGuard(&foreign_name);

        enable_autostart(
            &mihorod_name,
            &autostart_command(Path::new("C:\\bin\\mihorod.exe")),
        )?;
        enable_autostart(&foreign_name, "\"C:\\other.exe\" foo")?;

        // Other tests (and any real installation) may register mihorod-shaped
        // entries too; scope the assertion to this test's throwaway names.
        let mine: Vec<String> = registered_mihorod_services()?
            .into_iter()
            .filter(|name| name.starts_with(&prefix))
            .collect();
        // The guard still borrows the name, so clone for the comparison.
        assert_eq!(mine, vec![mihorod_name.clone()]);
        Ok(())
    }

    #[test]
    fn test_ensure_single_registration_rejects_foreign_names() {
        assert!(ensure_single_registration("mihomo", &[]).is_ok());
        assert!(ensure_single_registration("mihomo", &[String::from("mihomo")]).is_ok());

        let err = ensure_single_registration("mihomo", &[String::from("other")]).unwrap_err();
        let message = err.to_string();
        assert!(message.contains("another mihoro registration exists"));
        assert!(message.contains("uninstall it first"));
        assert!(message.contains("`mihomo`"));

        let err = ensure_single_registration("mihomo", &[String::from("a"), String::from("b")])
            .unwrap_err();
        assert!(err.to_string().contains("a, b"));
    }

    #[test]
    fn test_ensure_definition_matches_name_guard() {
        let definition = DaemonDefinition {
            service_name: String::from("mihomo"),
            mihomo_binary_path: String::from("C:\\bin\\mihomo.exe"),
            mihomo_config_root: String::from("C:\\cfg\\mihomo"),
        };
        assert!(ensure_definition_matches(&definition, "mihomo").is_ok());

        let err = ensure_definition_matches(&definition, "mihomo-alt").unwrap_err();
        let message = err.to_string();
        assert!(message.contains("belongs to service `mihomo`"));
        assert!(message.contains("manage it with that config"));
        assert!(message.contains("re-run `mihoro init`"));
    }

    /// Definition rendering round-trips through a temporary state directory,
    /// and an equal definition is a skipped (idempotent) write.
    #[test]
    fn test_definition_roundtrip_and_idempotent_write() -> Result<()> {
        let dir = std::env::temp_dir().join(format!("mihoro-def-test-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir)?;
        let path = dir.join("daemon.toml");
        // The loaded definition must validate, so the binary path needs a
        // real file.
        let binary = dir.join("mihomo.exe");
        fs::write(&binary, b"mihomo binary placeholder")?;

        let definition = DaemonDefinition {
            service_name: String::from("mihomo"),
            mihomo_binary_path: binary.to_string_lossy().to_string(),
            mihomo_config_root: dir.join("config").to_string_lossy().to_string(),
        };

        assert!(write_definition_to(&path, &definition)?);
        assert_eq!(read_definition_from(&path)?, definition);

        // An equal definition is a skipped write; changed content renders again.
        assert!(!write_definition_to(&path, &definition)?);
        let changed = DaemonDefinition {
            mihomo_config_root: dir.join("other").to_string_lossy().to_string(),
            ..definition
        };
        assert!(write_definition_to(&path, &changed)?);
        assert_eq!(read_definition_from(&path)?, changed);

        let _ = fs::remove_dir_all(&dir);
        Ok(())
    }

    #[test]
    fn test_read_definition_errors() -> Result<()> {
        let dir = std::env::temp_dir().join(format!("mihoro-def-err-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir)?;

        // Missing file.
        let err = read_definition_from(&dir.join("missing.toml")).unwrap_err();
        assert!(err.to_string().contains("run `mihoro init` first"));

        // Corrupt TOML.
        let corrupt = dir.join("corrupt.toml");
        fs::write(&corrupt, "not = [valid")?;
        let err = read_definition_from(&corrupt).unwrap_err();
        assert!(err.to_string().contains("outdated or corrupt"));

        // Validation: an empty binary path.
        let empty_binary = dir.join("empty-binary.toml");
        fs::write(
            &empty_binary,
            "service_name = \"mihomo\"\nmihomo_binary_path = \"\"\nmihomo_config_root = \"C:\\cfg\"\n",
        )?;
        let err = read_definition_from(&empty_binary).unwrap_err();
        assert!(err.to_string().contains("outdated or corrupt"));

        // Validation: the binary does not exist.
        let missing_binary = dir.join("missing-binary.toml");
        fs::write(
            &missing_binary,
            format!(
                "service_name = \"mihomo\"\nmihomo_binary_path = \"{}\"\nmihomo_config_root = \"C:\\cfg\"\n",
                dir.join("no-such-binary.exe").display()
            ),
        )?;
        let err = read_definition_from(&missing_binary).unwrap_err();
        assert!(err.to_string().contains("outdated or corrupt"));

        let _ = fs::remove_dir_all(&dir);
        Ok(())
    }

    #[test]
    fn test_missing_registry_key_is_file_not_found() {
        // Opening a key that does not exist fails with
        // HRESULT_FROM_WIN32(ERROR_FILE_NOT_FOUND) - the exact case
        // `registered_mihorod_services` treats as "no registrations".
        let missing = format!(
            r"Software\Microsoft\Windows\CurrentVersion\Run\mihoro-missing-{}",
            std::process::id()
        );
        let err = windows_registry::CURRENT_USER.open(missing).unwrap_err();
        assert_eq!(err.code().0, 0x8007_0002_u32 as i32);
    }

    /// The lenient ownership read never validates supervision inputs and
    /// maps a missing or unparseable definition to `None` - uninstall
    /// cleanup must stay possible even when the registered binary is gone.
    #[test]
    fn test_try_read_definition_is_lenient() -> Result<()> {
        let dir = std::env::temp_dir().join(format!("mihoro-def-try-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir)?;
        let path = dir.join("daemon.toml");

        // Missing file: nothing to attribute.
        assert!(try_read_definition_from(&path).is_none());

        // Corrupt TOML: unparseable, nothing to attribute.
        fs::write(&path, "not = [valid")?;
        assert!(try_read_definition_from(&path).is_none());

        // A parseable definition is returned as-is, without validation - the
        // binary path here does not exist and that must not matter. TOML
        // literal strings keep the Windows backslash paths verbatim.
        fs::write(
            &path,
            "service_name = \"mihomo\"\nmihomo_binary_path = 'C:\\nowhere\\mihomo.exe'\nmihomo_config_root = 'C:\\cfg'\n",
        )?;
        let definition = try_read_definition_from(&path).expect("parses");
        assert_eq!(definition.service_name, "mihomo");
        assert_eq!(definition.mihomo_binary_path, "C:\\nowhere\\mihomo.exe");

        let _ = fs::remove_dir_all(&dir);
        Ok(())
    }
}
