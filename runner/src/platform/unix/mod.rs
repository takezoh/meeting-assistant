//! The Unix backend: paths, files, processes, the lock, time, keep-awake, notifications and the LaunchAgent.

use std::cell::RefCell;
use std::fs::{self, File, Metadata, OpenOptions};
use std::io::{self, Write};
use std::os::fd::AsRawFd;
use std::os::unix::fs::{DirBuilderExt, MetadataExt, OpenOptionsExt, PermissionsExt};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use serde_json::{Value, json};

use crate::config::{self, Config};
use crate::error::{Context, Error, Result};
use crate::files::parent;
use crate::log;
use crate::stages::{self, join};
use crate::time::LocalTime;

mod directory;
pub mod launchagent;
mod process;
pub mod setup;

use crate::platform::TrashResult;
pub use directory::Directory;
pub use process::{Completed, Finished, custom, end_group, group_leftovers, in_own_session, run, run_within};

pub const PATH: &str = "/opt/homebrew/bin:/usr/local/bin:/usr/bin:/bin:/usr/sbin:/sbin";

/// Moves an original recording to the user's trash after verifying the opened file.
pub fn trash_recording(
    root: &str,
    filename: &str,
    expected_size: u64,
    expected_mtime: f64,
    expected_sha256: &str,
    requested_sha256: &str,
) -> TrashResult {
    #[cfg(target_os = "macos")]
    {
        directory::trash_recording(
            root,
            filename,
            expected_size,
            expected_mtime,
            expected_sha256,
            requested_sha256,
        )
    }
    #[cfg(not(target_os = "macos"))]
    {
        let _ = (
            root,
            filename,
            expected_size,
            expected_mtime,
            expected_sha256,
            requested_sha256,
        );
        TrashResult::Refused("moving a recording to the trash is not supported on this system yet".into())
    }
}
/// Nothing besides the job: allowing /tmp did not stop the message on Claude Code's own folder (2026-11-29).
pub const SCRATCH: &[String] = &[];
pub const PYTHON_FLAGS: &[&str] = &["-E", "-s"];
const DEFAULT_VENV_PYTHON: &str = "~/.cache/meeting-report/venv/bin/python";

const APP_NAME: &str = "MeetingMinutesRunner";

/// The installed meeting-assistant executable used to ask where recordings are saved.
pub fn installed_meeting_assistant() -> Option<String> {
    #[cfg(target_os = "macos")]
    {
        let own = join(
            &config::home(),
            "Applications/Meeting Assistant.app/Contents/MacOS/meeting-assistant",
        );
        if Path::new(&own).exists() {
            return Some(own);
        }
        let system = "/Applications/Meeting Assistant.app/Contents/MacOS/meeting-assistant";
        if Path::new(system).exists() {
            return Some(system.into());
        }
    }
    None
}

pub fn default_venv_python() -> String {
    DEFAULT_VENV_PYTHON.into()
}

pub fn check_processing(_processing: &config::ProcessingConfig) -> Result<()> {
    Ok(())
}

const SYSTEM_READ_ROOTS: &[&str] = &[
    "/bin",
    "/sbin",
    "/usr",
    "/lib",
    "/lib64",
    "/etc",
    "/dev",
    "/proc",
    "/sys",
    "/System",
    "/Library",
    "/private/etc",
];

pub(crate) fn read_grants_overlap(a: &Path, b: &Path) -> bool {
    a == b || a.starts_with(b) || b.starts_with(a)
}

pub(crate) fn unsafe_read_root(path: &Path) -> bool {
    if path.parent().is_none() {
        return true;
    }
    SYSTEM_READ_ROOTS
        .iter()
        .map(Path::new)
        .any(|root| path == root || path.starts_with(root) || root.starts_with(path))
}

pub fn support_dir() -> String {
    join(&config::home(), &format!("Library/Application Support/{APP_NAME}"))
}

/// Where `install` puts the runner, so that the agent runs what was installed and not the checkout.
pub fn installed_program() -> String {
    join(&support_dir(), "bin/meeting-minutes-runner")
}

/// Where `install` puts the meeting-report skill that the program carries.
///
/// Not under Application Support: stage 2's sandbox and permission rules name this folder, and they have only been
/// tried with paths without a space (2026-11-29). Not under Caches either, which macOS may empty.
pub fn installed_skill() -> String {
    join(&config::home(), ".local/share/meeting-minutes-runner/meeting-report")
}

pub fn jobs_dir() -> String {
    join(&config::home(), &format!("Library/Caches/{APP_NAME}/jobs"))
}

pub fn staging_dir() -> String {
    join(&config::home(), &format!("Library/Caches/{APP_NAME}/staging"))
}

pub fn log_dir() -> String {
    join(&config::home(), &format!("Library/Logs/{APP_NAME}"))
}

/// The path as the backend passes it to ordinary Win32 or Python calls. Unix keeps it unchanged.
pub fn plain_path(path: PathBuf) -> Result<PathBuf> {
    Ok(path)
}

/// Removes the link itself, not what it points to. Unix links are files.
pub fn remove_link(path: &str) -> io::Result<()> {
    fs::remove_file(path)
}

/// Removes the installed program, treating a missing program as already removed.
pub fn remove_program(path: &str, _support: &str) -> Result<Option<String>> {
    match fs::remove_file(path) {
        Ok(()) => Ok(None),
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(None),
        Err(error) => Err(Error::new(format!("removing {path}: {error}"))),
    }
}

/// Unix deletes a running program without leftovers, so there is nothing to clean up.
pub fn remove_program_leftovers(_support: &str) -> Result<()> {
    Ok(())
}

/// Sets the runner's child environment: the PATH with claude's folder, and the telemetry switch.
pub fn child_environment(command: &mut Command, claude: &str) {
    let claude_dir = parent(claude);
    let path = if claude_dir.is_empty() {
        PATH.to_string()
    } else {
        format!("{PATH}:{claude_dir}")
    };
    command.env("PATH", path).env("PYANNOTE_METRICS_ENABLED", "0");
}

/// A new private file, failing if anything is already there.
pub fn create_private_file(path: &str) -> io::Result<File> {
    OpenOptions::new().write(true).create_new(true).mode(0o600).open(path)
}

/// A new private folder, failing if anything is already there.
pub fn make_private_dir(path: &str) -> io::Result<()> {
    fs::DirBuilder::new().mode(0o700).create(path)
}

/// Makes a file executable for its user or readable by all, as the skill's files are installed.
pub fn set_executable(path: &str, executable: bool) -> io::Result<()> {
    let mode = if executable { 0o755 } else { 0o644 };
    fs::set_permissions(path, fs::Permissions::from_mode(mode))
}

/// Takes the runner's lock without waiting: None when another runner holds it.
pub fn take_lock(path: &str) -> Result<Option<File>> {
    if let Some(folder) = Path::new(path).parent() {
        fs::create_dir_all(folder).context(|| format!("making {}", folder.display()))?;
    }
    let file = OpenOptions::new()
        .read(true)
        .write(true)
        .create(true)
        .truncate(false)
        .mode(0o600)
        .open(path)
        .context(|| format!("opening {path}"))?;
    // SAFETY: flock only operates on the open descriptor.
    if unsafe { libc::flock(file.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) } == 0 {
        return Ok(Some(file));
    }
    let error = io::Error::last_os_error();
    if error.raw_os_error() == Some(libc::EWOULDBLOCK) {
        return Ok(None);
    }
    Err(Error::new(format!("locking {path}: {error}")))
}

/// Whether a lock file exists and another holder has it locked. Does not create the file.
pub(crate) fn lock_held(path: &str) -> Result<bool> {
    let file = match OpenOptions::new().read(true).write(true).open(path) {
        Ok(file) => file,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(false),
        Err(error) => return Err(Error::new(format!("opening {path}: {error}"))),
    };
    // SAFETY: flock only operates on the open descriptor.
    if unsafe { libc::flock(file.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) } == 0 {
        // SAFETY: release the probe lock before closing the descriptor.
        let _ = unsafe { libc::flock(file.as_raw_fd(), libc::LOCK_UN) };
        return Ok(false);
    }
    let error = io::Error::last_os_error();
    if error.raw_os_error() == Some(libc::EWOULDBLOCK) {
        Ok(true)
    } else {
        Err(Error::new(format!("locking {path}: {error}")))
    }
}

/// The modification time as Python's `st_mtime` computes it, so that a time read back from the state file
/// compares equal to the file's.
pub fn mtime(metadata: &Metadata) -> f64 {
    metadata.mtime() as f64 + metadata.mtime_nsec() as f64 * 1e-9
}

pub(crate) fn uid() -> u32 {
    // SAFETY: getuid cannot fail and touches no memory.
    unsafe { libc::getuid() }
}

pub fn harness_tmp() -> Vec<String> {
    let uid = uid();
    vec![format!("/tmp/claude-{uid}"), format!("/private/tmp/claude-{uid}")]
}

/// The Python installation a venv was made from, which its interpreter reads at start.
pub fn python_home(venv: &str) -> String {
    let config = fs::read_to_string(join(venv, "pyvenv.cfg")).unwrap_or_default();
    config
        .lines()
        .filter_map(|line| line.split_once('='))
        .find(|(key, _)| key.trim() == "home")
        .map(|(_, value)| parent(value.trim()))
        .unwrap_or_else(|| venv.to_string())
}

/// The local time now, and its milliseconds.
pub fn local_now() -> (LocalTime, u32) {
    let since_epoch = SystemTime::now().duration_since(UNIX_EPOCH).unwrap_or_default();
    let seconds = since_epoch.as_secs() as libc::time_t;
    // SAFETY: localtime_r writes only into `tm`, which lives on this stack.
    let tm = unsafe {
        let mut tm: libc::tm = std::mem::zeroed();
        libc::localtime_r(&seconds, &mut tm);
        tm
    };
    let field = |value: libc::c_int| u32::try_from(value).unwrap_or(0);
    let time = LocalTime {
        year: tm.tm_year + 1900,
        month: field(tm.tm_mon + 1),
        day: field(tm.tm_mday),
        hour: field(tm.tm_hour),
        minute: field(tm.tm_min),
        second: field(tm.tm_sec).min(59),
    };
    (time, since_epoch.subsec_millis())
}

/// Converts a local time with the platform's zone rules, including an epoch second of -1.
pub fn local_epoch(local: LocalTime) -> Result<i64> {
    // SAFETY: zero initializes the platform tm including its optional fields.
    let mut tm: libc::tm = unsafe { std::mem::zeroed() };
    tm.tm_year = local.year - 1900;
    tm.tm_mon = local.month as i32 - 1;
    tm.tm_mday = local.day as i32;
    tm.tm_hour = local.hour as i32;
    tm.tm_min = local.minute as i32;
    tm.tm_sec = local.second as i32;
    tm.tm_isdst = -1;
    // SAFETY: mktime updates only tm and libc's time-zone state.
    Ok(unsafe { libc::mktime(&mut tm) })
}

pub struct KeepAwake {
    child: RefCell<Option<Child>>,
}

impl Default for KeepAwake {
    fn default() -> Self {
        KeepAwake {
            child: RefCell::new(None),
        }
    }
}

/// Keeps the Mac awake with caffeinate until this process exits.
pub fn keep_awake(guard: &KeepAwake) {
    let mut caffeinate = guard.child.borrow_mut();
    if caffeinate.is_some() {
        return;
    }
    let pid = std::process::id().to_string();
    match Command::new("/usr/bin/caffeinate")
        .args(["-i", "-w", &pid])
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
    {
        Ok(child) => *caffeinate = Some(child),
        Err(error) => log::warn(format!("could not keep the Mac awake: {error}")),
    }
}

pub fn notify(title: &str, message: &str) {
    let mut command = Command::new("/usr/bin/osascript");
    command.args([
        "-e",
        "on run argv",
        "-e",
        "display notification (item 2 of argv) with title (item 1 of argv)",
        "-e",
        "end run",
        title,
        message,
    ]);
    if let Err(error) = process::run_within(command, Duration::from_secs(20)) {
        log::warn(format!("could not notify: {error}"));
    }
}

/// Builds stage 2's settings, prompt and claude command, writing the settings file and returning the plan
/// that the bundled generator reads from `MMR_STANDARD_GENERATE`.
#[allow(clippy::too_many_arguments)]
pub fn claude_plan(
    config: &Config,
    skill: &str,
    recording: &str,
    probe: &Value,
    job: &str,
    video: &str,
    settings_file: &str,
    generate: &config::GenerateOptions,
) -> Result<Value> {
    let python = &config.venv_python;
    let venv = parent(&parent(python));
    let settings = stages::stage2_settings(job, skill, &venv, &python_home(&venv), &harness_tmp(), SCRATCH)?;
    let prompt = stages::stage2_prompt_with(
        job,
        video,
        recording,
        probe,
        &config.self_name,
        python,
        skill,
        &stages::RenderOptions {
            format: generate.format,
            instructions: generate.instructions.is_some(),
            template: generate.template.is_some(),
        },
    );
    let command = stages::stage2_command(
        &config.claude,
        &prompt,
        settings_file,
        job,
        skill,
        python,
        &config.model,
        config.max_budget_usd,
    )?;
    let mut file = create_private_file(settings_file).context(|| format!("creating {settings_file}"))?;
    serde_json::to_writer(&mut file, &settings).context(|| format!("writing {settings_file}"))?;
    file.write_all(b"\n")?;
    Ok(json!({
        "command": command,
        "report": join(job, generate.format.report_name()),
        "media_type": generate.format.media_type(),
    }))
}

pub fn install_agent(program: &str, recordings: &str, log_dir: &str) -> Result<String> {
    let content = launchagent::property_list(&[program.to_string(), "run".into()], recordings, log_dir, PATH);
    launchagent::install(&content, log_dir)
}

pub fn uninstall_agent() -> Result<bool> {
    launchagent::uninstall()
}

pub fn agent_loaded() -> bool {
    launchagent::loaded()
}

pub fn which(name: &str) -> Option<String> {
    let path = std::env::var("PATH").ok()?;
    path.split(':')
        .filter(|dir| !dir.is_empty())
        .map(|dir| join(dir, name))
        .find(|candidate| fs::metadata(candidate).is_ok_and(|m| m.is_file() && m.permissions().mode() & 0o111 != 0))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::home;

    #[test]
    fn the_skill_is_installed_where_no_space_is() {
        let skill = installed_skill();
        let below_home = skill.strip_prefix(&home()).unwrap();
        assert!(!below_home.contains(char::is_whitespace), "{below_home}");
        assert!(!below_home.contains("Library"), "{below_home}");
    }
}
