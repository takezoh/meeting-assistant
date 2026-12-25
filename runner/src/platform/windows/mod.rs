//! The Windows backend: paths, files, processes, the lock, time, keep-awake, notifications and installation.

#[cfg(debug_assertions)]
use std::cell::RefCell;
use std::collections::BTreeMap;
use std::ffi::OsString;
use std::fs::{self, File, Metadata, OpenOptions};
use std::io;
use std::os::windows::fs::{MetadataExt, OpenOptionsExt};
use std::path::{Component, Path, PathBuf, Prefix};
use std::process::Command;
use std::sync::atomic::{AtomicU32, Ordering};
use std::time::{SystemTime, UNIX_EPOCH};

use serde_json::Value;
use windows_sys::Win32::Foundation::SYSTEMTIME;
use windows_sys::Win32::Storage::FileSystem::FILE_ATTRIBUTE_DIRECTORY;
use windows_sys::Win32::System::Power::{ES_CONTINUOUS, ES_SYSTEM_REQUIRED, SetThreadExecutionState};
use windows_sys::Win32::System::SystemInformation::GetLocalTime;
use windows_sys::Win32::System::Time::TzSpecificLocalTimeToSystemTimeEx;

use crate::config::{Config, GenerateOptions, ProcessingConfig};
use crate::error::{Context, Error, Result};
use crate::stages::{self, join};
use crate::time::{LocalTime, utc_epoch};

pub mod confinement;
mod directory;
pub mod gate;
pub mod install;
pub mod lanes;
mod process;
pub mod registry;
pub mod replacements;
pub mod runtime;
pub mod setup;
pub mod stage2;
mod toast;
pub mod watch;
pub(crate) mod winfs;

pub use directory::Directory;
pub use process::{Completed, custom, run};

pub const PYTHON_FLAGS: &[&str] = &["-E", "-s", "-X", "utf8"];

mod recycle;
mod trash;
pub use trash::trash_recording;

const APP_NAME: &str = "MeetingMinutesRunner";

fn local_app_data() -> String {
    match std::env::var("LOCALAPPDATA") {
        Ok(value) if !value.is_empty() => value,
        _ => join(&crate::config::home(), r"AppData\Local"),
    }
}

#[cfg(debug_assertions)]
thread_local! {
    static SUPPORT_OVERRIDE: RefCell<Option<String>> = const { RefCell::new(None) };
    static PROFILE_OVERRIDE: RefCell<Option<String>> = const { RefCell::new(None) };
}

/// Runs `f` with the installation support folder and confined profile name overridden for this
/// thread. Tests use it to work in temporary folders with a temporary `MeetingMinutesRunner.Test.*`
/// profile. This test seam is built only in debug builds, never in the release library.
#[cfg(debug_assertions)]
pub fn with_test_installation<R>(support: &str, profile_name: &str, f: impl FnOnce() -> R) -> R {
    struct Restore(Option<String>, Option<String>);
    impl Drop for Restore {
        fn drop(&mut self) {
            SUPPORT_OVERRIDE.with(|slot| *slot.borrow_mut() = self.0.take());
            PROFILE_OVERRIDE.with(|slot| *slot.borrow_mut() = self.1.take());
        }
    }
    let old_support = SUPPORT_OVERRIDE.with(|slot| slot.replace(Some(support.to_string())));
    let old_profile = PROFILE_OVERRIDE.with(|slot| slot.replace(Some(profile_name.to_string())));
    let _restore = Restore(old_support, old_profile);
    f()
}

#[cfg(debug_assertions)]
pub(crate) fn test_profile_override() -> Option<String> {
    PROFILE_OVERRIDE.with(|slot| slot.borrow().clone())
}

/// The person's real profile folder from the process token, regardless of overridden environment.
/// Built only in debug builds for tests, never in the release library.
#[cfg(debug_assertions)]
pub fn real_user_profile() -> Result<String> {
    Ok(confinement::user_profile_directory()?.to_string_lossy().into_owned())
}

pub fn support_dir() -> String {
    #[cfg(debug_assertions)]
    if let Some(value) = SUPPORT_OVERRIDE.with(|slot| slot.borrow().clone()) {
        return value;
    }
    join(&local_app_data(), APP_NAME)
}

pub fn installed_program() -> String {
    join(&support_dir(), r"bin\meeting-minutes-runner.exe")
}

pub fn installed_watch_program() -> String {
    join(&support_dir(), r"bin\meeting-minutes-runner-watch.exe")
}

/// The file name of the minutes program, installed beside the runner.
pub const MINUTES_PROGRAM: &str = "meeting-minutes.exe";

pub fn installed_minutes_program() -> String {
    join(&support_dir(), &format!(r"bin\{MINUTES_PROGRAM}"))
}

/// The minutes program beside this program: the installed one beside the installed runner, or the one the same
/// build made. Debug-build tests run from `target\debug\deps`, so there it is also looked for one folder up.
pub fn minutes_program() -> Result<PathBuf> {
    let current = std::env::current_exe().context(|| "finding this program".into())?;
    let folder = current
        .parent()
        .ok_or_else(|| Error::new("this program has no folder"))?;
    let beside = folder.join(MINUTES_PROGRAM);
    if beside.is_file() {
        return plain_path(beside);
    }
    #[cfg(debug_assertions)]
    if let Some(up) = folder.parent().map(|parent| parent.join(MINUTES_PROGRAM))
        && up.is_file()
    {
        return plain_path(up);
    }
    Err(Error::new(format!(
        "the minutes program {} is missing; install again",
        beside.display()
    )))
}

pub fn installed_skill() -> String {
    join(&support_dir(), "meeting-report")
}

pub fn jobs_dir() -> String {
    join(&support_dir(), "jobs")
}

pub fn staging_dir() -> String {
    join(&support_dir(), "staging")
}

pub fn log_dir() -> String {
    join(&support_dir(), "logs")
}

pub fn default_venv_python() -> String {
    let home = std::env::home_dir()
        .map(|path| path.to_string_lossy().into_owned())
        .unwrap_or_default();
    join(&home, r".cache\meeting-report\venv\Scripts\python.exe")
}

/// The installed meeting-assistant executable used to ask where recordings are saved.
pub fn installed_meeting_assistant() -> Option<String> {
    Some(join(
        &join(&local_app_data(), "Programs"),
        r"MeetingAssistant\meeting-assistant.exe",
    ))
}

/// Maps the extended-length prefixes that `canonicalize` returns to ordinary drive or UNC paths.
/// Device and other namespaces are refused.
pub fn plain_path(path: PathBuf) -> Result<PathBuf> {
    let mut components = path.components();
    let Some(Component::Prefix(prefix)) = components.next() else {
        return Ok(path);
    };
    match prefix.kind() {
        Prefix::VerbatimDisk(letter) => {
            let mut out = PathBuf::from(format!("{}:\\", letter as char));
            for component in components {
                match component {
                    Component::RootDir => {}
                    Component::Normal(name) => out.push(name),
                    _ => return Err(Error::new(format!("unsupported path {}", path.display()))),
                }
            }
            Ok(out)
        }
        Prefix::VerbatimUNC(server, share) => {
            let mut root = OsString::from(r"\\");
            root.push(server);
            root.push("\\");
            root.push(share);
            let mut out = PathBuf::from(root);
            for component in components {
                match component {
                    Component::RootDir => {}
                    Component::Normal(name) => out.push(name),
                    _ => return Err(Error::new(format!("unsupported path {}", path.display()))),
                }
            }
            Ok(out)
        }
        Prefix::Disk(_) | Prefix::UNC(_, _) => Ok(path),
        Prefix::Verbatim(_) | Prefix::DeviceNS(_) => {
            Err(Error::new(format!("unsupported path namespace {}", path.display())))
        }
    }
}

/// Removes a link itself, not what it points to. A junction or directory symlink is removed with
/// `remove_dir`, a file symlink with `remove_file`.
pub fn remove_link(path: &str) -> io::Result<()> {
    let metadata = fs::symlink_metadata(path)?;
    if metadata.file_attributes() & FILE_ATTRIBUTE_DIRECTORY != 0 {
        fs::remove_dir(path)
    } else {
        fs::remove_file(path)
    }
}

const LEFTOVER_PREFIX: &str = "meeting-minutes-runner-leftover-";
static ASIDE_COUNTER: AtomicU32 = AtomicU32::new(0);

/// Windows refuses to delete a running program, but allows renaming it; deleting it after the rename still
/// fails. Move it within the runner's support folder, which is on the same drive, under a leftover name.
fn move_program_aside(path: &str, support: &Path) -> io::Result<PathBuf> {
    fs::create_dir_all(support)?;
    loop {
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map_or(0, |elapsed| elapsed.subsec_nanos());
        let count = ASIDE_COUNTER.fetch_add(1, Ordering::Relaxed);
        let target = support.join(format!("{LEFTOVER_PREFIX}{}-{nanos}-{count}.exe", std::process::id()));
        match fs::rename(path, &target) {
            Ok(()) => return Ok(target),
            Err(error) if error.kind() == io::ErrorKind::AlreadyExists => continue,
            Err(error) => return Err(error),
        }
    }
}

/// Deletes leftover programs from earlier runs that are no longer running; a running leftover is ignored.
pub fn remove_program_leftovers(support: &str) -> Result<()> {
    let support = PathBuf::from(support);
    let entries = match fs::read_dir(&support) {
        Ok(entries) => entries,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(()),
        Err(error) => return Err(Error::new(format!("reading {}: {error}", support.display()))),
    };
    for entry in entries.flatten() {
        if entry.file_name().to_string_lossy().starts_with(LEFTOVER_PREFIX) {
            let _ = fs::remove_file(entry.path());
        }
    }
    Ok(())
}

/// Removes the installed program, moving a running one to a leftover name in `support`.
pub fn remove_program(path: &str, support: &str) -> Result<Option<String>> {
    remove_program_leftovers(support)?;
    match fs::remove_file(path) {
        Ok(()) => Ok(None),
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(None),
        Err(error) if error.kind() == io::ErrorKind::PermissionDenied => move_program_aside(path, Path::new(support))
            .map(|leftover| Some(leftover.to_string_lossy().into_owned()))
            .map_err(|move_error| {
                Error::new(format!(
                    "removing {path}: {error}; moving it aside failed: {move_error}"
                ))
            }),
        Err(error) => Err(Error::new(format!("removing {path}: {error}"))),
    }
}

/// Debug-build test seam: keeps `setup` and `install` from writing the logon entry or starting the
/// watcher, so tests on any PC never arm a real watcher. Release builds never honor it.
pub(crate) fn test_watcher_unarmed() -> bool {
    #[cfg(debug_assertions)]
    {
        std::env::var_os("MMR_TEST_WATCHER_UNARMED").is_some()
    }
    #[cfg(not(debug_assertions))]
    {
        false
    }
}

pub fn child_environment(command: &mut Command, _claude: &str) {
    command
        .env("PYTHONUTF8", "1")
        .env("PYANNOTE_METRICS_ENABLED", "0")
        .env("NoDefaultCurrentDirectoryInExePath", "1");
}

pub fn create_private_file(path: &str) -> io::Result<File> {
    OpenOptions::new().write(true).create_new(true).open(path)
}

pub fn make_private_dir(path: &str) -> io::Result<()> {
    fs::DirBuilder::new().create(path)
}

pub fn set_executable(_path: &str, _executable: bool) -> io::Result<()> {
    Ok(())
}

fn lock_options() -> OpenOptions {
    let mut options = OpenOptions::new();
    options.read(true).write(true).share_mode(1 | 2);
    options
}

pub fn take_lock(path: &str) -> Result<Option<File>> {
    if let Some(folder) = Path::new(path).parent() {
        fs::create_dir_all(folder).context(|| format!("making {}", folder.display()))?;
    }
    let file = lock_options()
        .create(true)
        .truncate(false)
        .open(path)
        .context(|| format!("opening {path}"))?;
    match file.try_lock() {
        Ok(()) => Ok(Some(file)),
        Err(fs::TryLockError::WouldBlock) => Ok(None),
        Err(fs::TryLockError::Error(error)) => Err(Error::new(format!("locking {path}: {error}"))),
    }
}

/// Whether a lock file exists and another holder has it locked. Does not create the file.
pub(crate) fn lock_held(path: &str) -> Result<bool> {
    let file = match lock_options().open(path) {
        Ok(file) => file,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(false),
        Err(error) => return Err(Error::new(format!("opening {path}: {error}"))),
    };
    match file.try_lock() {
        Ok(()) => Ok(false),
        Err(fs::TryLockError::WouldBlock) => Ok(true),
        Err(fs::TryLockError::Error(error)) => Err(Error::new(format!("locking {path}: {error}"))),
    }
}

pub fn watch_lock_path() -> String {
    join(&support_dir(), "watch.lock")
}

pub fn watch_event_name() -> String {
    watch::event_name(&support_dir())
}

pub fn watch_running() -> Result<bool> {
    watch::loop_running(&watch_lock_path())
}

pub fn watch_registered() -> Result<bool> {
    registry::is_registered(&installed_watch_program())
}

pub fn mtime(metadata: &Metadata) -> f64 {
    let ticks = metadata.last_write_time() as i64 - 116_444_736_000_000_000i64;
    let seconds = ticks.div_euclid(10_000_000);
    let fraction = ticks.rem_euclid(10_000_000);
    seconds as f64 + fraction as f64 * 1e-7
}

pub fn local_now() -> (LocalTime, u32) {
    let mut time: SYSTEMTIME = unsafe { std::mem::zeroed() };
    // SAFETY: GetLocalTime writes only into `time`.
    unsafe { GetLocalTime(&mut time) };
    let local = LocalTime {
        year: time.wYear as i32,
        month: time.wMonth as u32,
        day: time.wDay as u32,
        hour: time.wHour as u32,
        minute: time.wMinute as u32,
        second: (time.wSecond as u32).min(59),
    };
    (local, time.wMilliseconds as u32)
}

pub fn local_epoch(local: LocalTime) -> Result<i64> {
    let to_u16 = |value: i32| u16::try_from(value).map_err(|_| Error::new(format!("cannot convert {local} to UTC")));
    let local_system = SYSTEMTIME {
        wYear: to_u16(local.year)?,
        wMonth: u16::try_from(local.month).map_err(|_| Error::new(format!("cannot convert {local} to UTC")))?,
        wDayOfWeek: 0,
        wDay: u16::try_from(local.day).map_err(|_| Error::new(format!("cannot convert {local} to UTC")))?,
        wHour: u16::try_from(local.hour).map_err(|_| Error::new(format!("cannot convert {local} to UTC")))?,
        wMinute: u16::try_from(local.minute).map_err(|_| Error::new(format!("cannot convert {local} to UTC")))?,
        wSecond: u16::try_from(local.second).map_err(|_| Error::new(format!("cannot convert {local} to UTC")))?,
        wMilliseconds: 0,
    };
    let mut utc_system: SYSTEMTIME = unsafe { std::mem::zeroed() };
    // SAFETY: both pointers are valid for the call; null uses the current time zone.
    let ok = unsafe { TzSpecificLocalTimeToSystemTimeEx(std::ptr::null(), &local_system, &mut utc_system) };
    if ok == 0 {
        return Err(Error::new(format!("cannot convert {local} to UTC")));
    }
    let utc = LocalTime::new(
        utc_system.wYear as i32,
        utc_system.wMonth as u32,
        utc_system.wDay as u32,
        utc_system.wHour as u32,
        utc_system.wMinute as u32,
        utc_system.wSecond as u32,
    )
    .ok_or_else(|| Error::new(format!("cannot convert {local} to UTC")))?;
    Ok(utc_epoch(utc))
}

#[derive(Default)]
pub struct KeepAwake {
    _private: (),
}

pub fn keep_awake(_guard: &KeepAwake) {
    // SAFETY: one call sets the calling thread's execution state.
    unsafe {
        SetThreadExecutionState(ES_CONTINUOUS | ES_SYSTEM_REQUIRED);
    }
}

pub fn notify(title: &str, message: &str) {
    toast::notify(title, message);
}

/// Whether an installation lane has its profile and a current runtime layout, so a run can use it.
pub(crate) fn lane_is_provisioned() -> bool {
    let support = support_dir();
    confinement::profile_present(&replacements::active_profile_name()).unwrap_or(false)
        && runtime::current_layout(&support).is_ok()
}

/// Reruns the offline self-check when the pass record is missing, stale or invalid, and writes a
/// fresh record on success. A failed rerun is recorded with the runner version and Windows build so
/// it is not repeated until either changes or setup/install runs again.
pub(crate) fn ensure_self_check_record() -> Result<()> {
    let support = support_dir();
    if let Some(reason) = gate::current_failure(&support)? {
        return Err(Error::new(reason));
    }
    match gate::require_passed(&support) {
        Ok(()) => Ok(()),
        Err(existing) => {
            let failure = match confinement::self_check() {
                Ok(result) if result.passed => {
                    let record = gate::SelfCheckRecord::current_pass()?;
                    gate::write_record(&support, &record)?;
                    return Ok(());
                }
                Ok(result) => format!("the offline self-check failed: {}", result.failures.join("; ")),
                Err(error) => format!("the offline self-check could not run: {error}"),
            };
            let message = format!("{existing}; rerunning the offline self-check failed: {failure}");
            if let Err(error) = gate::write_failure_record(&support, &message) {
                return Err(Error::new(format!(
                    "{message}; recording the failed self-check also failed: {error}"
                )));
            }
            Err(Error::new(message))
        }
    }
}

/// The current recorded self-check failure reason, if a run should not attempt the check again yet.
pub(crate) fn self_check_off_reason() -> Result<Option<String>> {
    gate::current_failure(&support_dir())
}

/// Refuses Windows generation before any recording or attempt unless the offline self-check passed
/// for this runner and Windows build, the confined runtime exists, and the installation profile exists.
pub fn preflight_generation() -> Result<()> {
    let support = support_dir();
    gate::require_passed(&support)?;
    runtime::current_layout(&support)?;
    let _profile = replacements::active_profile()?;
    Ok(())
}

#[allow(clippy::too_many_arguments)]
pub fn claude_plan(
    config: &Config,
    skill: &str,
    recording: &str,
    probe: &Value,
    job: &str,
    video: &str,
    settings_file: &str,
    generate: &GenerateOptions,
) -> Result<Value> {
    preflight_generation()?;
    let support = support_dir();
    let layout = runtime::current_layout(&support)?;
    let profile_name = replacements::active_profile_name();
    let settings = Path::new(settings_file);
    let attempt = settings
        .parent()
        .ok_or_else(|| Error::new("the stage 2 settings file has no attempt folder"))?;
    let attempt_text = attempt.to_string_lossy().into_owned();
    let mcp_config = join(&attempt_text, "stage2-mcp.json");
    let context_file = join(&attempt_text, "stage2-context.json");
    let cache_dir = join(&attempt_text, "cache");
    Directory::ensure(Path::new(&cache_dir))?;
    let minutes = minutes_program()?.to_string_lossy().into_owned();
    let timeout_secs = ((config.stage2_timeout_min * 60.0).round() as u64).clamp(1, 24 * 60 * 60);
    let prompt = stages::stage2_prompt_windows(
        job,
        video,
        recording,
        probe,
        &config.self_name,
        skill,
        &stages::RenderOptions {
            format: generate.format,
            instructions: generate.instructions.is_some(),
            template: generate.template.is_some(),
        },
    );
    let input = stage2::PlanInput {
        claude: &config.claude,
        minutes_program: &minutes,
        skill,
        generator_dir: job,
        settings_file,
        mcp_config: &mcp_config,
        context_file: &context_file,
        profile_name: &profile_name,
        layout: &layout,
        cache_dir: Some(&cache_dir),
        timeout_secs,
        test_helpers: BTreeMap::new(),
    };
    let plan = stage2::write_plan(&input, &prompt, generate, &config.model, config.max_budget_usd)?;
    Ok(serde_json::to_value(plan)?)
}

pub fn check_processing(processing: &ProcessingConfig) -> Result<()> {
    check_processing_at(processing, &support_dir())
}

/// The Windows processing check against an explicit support folder, for debug-build tests only.
#[cfg(debug_assertions)]
pub fn check_processing_in(processing: &ProcessingConfig, support: &str) -> Result<()> {
    check_processing_at(processing, support)
}

fn check_processing_at(processing: &ProcessingConfig, support: &str) -> Result<()> {
    let mut configured: Option<String> = None;
    for (name, stage) in [
        ("transcribe", &processing.transcribe),
        ("generate", &processing.generate),
        ("destination", &processing.destination),
        ("files", &processing.files.stage),
    ] {
        if let Some(script) = &stage.script {
            let key = format!("{name}.script");
            replacements::classify_script(&key, script)?;
            configured.get_or_insert(key);
        }
    }
    if let Some(key) = configured {
        gate::require_passed(support).map_err(|error| Error::new(format!("{key}: {error}")))?;
        runtime::current_layout(support).map_err(|error| Error::new(format!("{key}: {error}")))?;
    } else if !processing.transcribe.read.is_empty() {
        return Err(Error::new("transcribe.read: read grants require a transcribe script"));
    }
    Ok(())
}

pub fn install_agent(_program: &str, _recordings: &str, _log_dir: &str) -> Result<String> {
    Ok(String::new())
}

pub fn uninstall_agent() -> Result<bool> {
    Ok(false)
}

pub fn agent_loaded() -> bool {
    false
}

pub fn which(name: &str) -> Option<String> {
    if name.is_empty() || name.contains(['/', '\\']) {
        return None;
    }
    let path = std::env::var_os("PATH")?;
    let extensions: Vec<String> = std::env::var("PATHEXT")
        .map(|value| {
            value
                .split(';')
                .filter(|extension| !extension.is_empty())
                .map(|extension| extension.to_ascii_lowercase())
                .collect()
        })
        .unwrap_or_else(|_| vec![".com".into(), ".exe".into(), ".bat".into(), ".cmd".into()]);
    let has_extension = Path::new(name).extension().is_some();
    for directory in std::env::split_paths(&path) {
        if directory.as_os_str().is_empty() {
            continue;
        }
        let direct = directory.join(name);
        if has_extension {
            if direct.is_file() {
                return Some(direct.to_string_lossy().into_owned());
            }
            continue;
        }
        for extension in &extensions {
            let candidate = directory.join(format!("{name}{extension}"));
            if candidate.is_file() {
                return Some(candidate.to_string_lossy().into_owned());
            }
        }
        if direct.is_file() {
            return Some(direct.to_string_lossy().into_owned());
        }
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn canonical_paths_become_ordinary_drive_and_unc_paths() {
        assert_eq!(
            plain_path(PathBuf::from(r"\\?\C:\a b\日本語")).unwrap(),
            PathBuf::from(r"C:\a b\日本語")
        );
        assert_eq!(
            plain_path(PathBuf::from(r"\\?\UNC\server\share\a b\日本語")).unwrap(),
            PathBuf::from(r"\\server\share\a b\日本語")
        );
        assert_eq!(
            plain_path(PathBuf::from(r"C:\ordinary\path")).unwrap(),
            PathBuf::from(r"C:\ordinary\path")
        );
        assert!(plain_path(PathBuf::from(r"\\?\Volume{01234567-89ab-cdef-0123-456789abcdef}\x")).is_err());
        assert!(plain_path(PathBuf::from(r"\\.\pipe\name")).is_err());
    }
}
