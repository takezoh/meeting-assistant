#![cfg(windows)]

//! The real Windows system's handling of junctions, hard links, locks, state and the installed skill.

use std::ffi::OsString;
use std::fs;
use std::io::{Read, Write};
use std::net::TcpListener;
use std::os::windows::fs::{MetadataExt, OpenOptionsExt};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::atomic::{AtomicU32, Ordering};
use std::sync::mpsc;
use std::thread;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use meeting_minutes_runner::config::{Config, GenerateOptions, ProcessingConfig};
use meeting_minutes_runner::platform::windows::confinement::{self, ConfinedCommand, GrantAccess, Profile};
use meeting_minutes_runner::platform::windows::{gate, runtime, with_test_installation};
use meeting_minutes_runner::platform::{self, Directory, ReadGrant};
use meeting_minutes_runner::protocol::{Artifact, RelativePath, ReportMetadata, VerifiedArtifact};
use meeting_minutes_runner::runner::{Outcome, System};
use meeting_minutes_runner::setup::sha256_hex;
use meeting_minutes_runner::skill;
use meeting_minutes_runner::stages::{self, join};
use meeting_minutes_runner::state::{Entries, Entry, Status};
use meeting_minutes_runner::system::HostSystem;

const REC: &str = "2026-11-26_10-00-00_GoogleMeet.mp4";

static COUNTER: AtomicU32 = AtomicU32::new(0);

struct TempDir(PathBuf);

impl TempDir {
    fn new() -> TempDir {
        let n = COUNTER.fetch_add(1, Ordering::Relaxed);
        let path = std::env::temp_dir().join(format!("minutes-runner-win-test-{}-{n}", std::process::id()));
        fs::create_dir_all(&path).unwrap();
        let path = platform::plain_path(fs::canonicalize(path).unwrap()).unwrap();
        TempDir(path)
    }

    fn path(&self, name: &str) -> String {
        join(&self.0.to_string_lossy(), name)
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

fn junction(link: &Path, target: &Path) {
    let status = Command::new("cmd.exe")
        .args(["/C", "mklink", "/J"])
        .arg(link)
        .arg(target)
        .status()
        .unwrap();
    assert!(
        status.success(),
        "mklink /J failed for {} -> {}",
        link.display(),
        target.display()
    );
}

struct Setup {
    tmp: TempDir,
    system: HostSystem,
    recordings: String,
    job: String,
}

fn setup() -> Setup {
    let tmp = TempDir::new();
    let recordings = tmp.path("rec");
    fs::create_dir_all(&recordings).unwrap();
    fs::write(join(&recordings, REC), b"original recording").unwrap();
    let mut config = Config::new(
        Some(recordings.clone()),
        "A".into(),
        "2026-11-25T00:00:00".into(),
        String::new(),
        "C:\\venv\\Scripts\\python.exe".into(),
    );
    config.generate = false;
    config.state_file = tmp.path("state.json");
    config.lock_file = tmp.path("lock");
    config.jobs_dir = tmp.path("jobs");
    config.staging_dir = tmp.path("staging");
    config.log_dir = tmp.path("logs");
    config.notify = false;
    let processing_jobs = join(&config.jobs_dir, ".processing-v1");
    let job = stages::job_dir(&processing_jobs, REC);
    fs::create_dir_all(&job).unwrap();
    let system = HostSystem::new(config, recordings.clone()).unwrap();
    Setup {
        tmp,
        system,
        recordings,
        job,
    }
}

#[test]
fn discarding_a_job_that_is_a_junction_removes_the_link_only() {
    let s = setup();
    let elsewhere = s.tmp.path("elsewhere");
    fs::create_dir_all(&elsewhere).unwrap();
    fs::write(join(&elsewhere, "kept.txt"), "kept").unwrap();
    fs::remove_dir_all(&s.job).unwrap();
    junction(Path::new(&s.job), Path::new(&elsewhere));
    s.system.discard_job(REC).unwrap();
    assert!(fs::symlink_metadata(&s.job).is_err());
    assert_eq!(fs::read_to_string(join(&elsewhere, "kept.txt")).unwrap(), "kept");
}

#[test]
fn discarding_a_job_removes_a_junction_inside_it_without_following_it() {
    let s = setup();
    let elsewhere = s.tmp.path("elsewhere");
    fs::create_dir_all(&elsewhere).unwrap();
    fs::write(join(&elsewhere, "kept.txt"), "kept").unwrap();
    fs::write(join(&s.job, "file.txt"), "x").unwrap();
    junction(&PathBuf::from(&s.job).join("linked"), Path::new(&elsewhere));
    s.system.discard_job(REC).unwrap();
    assert!(fs::symlink_metadata(&s.job).is_err());
    assert_eq!(fs::read_to_string(join(&elsewhere, "kept.txt")).unwrap(), "kept");
}

#[test]
fn a_hard_linked_input_is_refused() {
    let s = setup();
    let secret = s.tmp.path("secret.txt");
    fs::write(&secret, "secret").unwrap();
    fs::hard_link(&secret, join(&s.job, "report.html")).unwrap();
    let directory = Directory::open(Path::new(&s.job)).unwrap();
    let error = directory
        .trusted_input(&RelativePath::new("report.html").unwrap(), 1024)
        .unwrap_err();
    assert!(error.to_string().contains("not a regular file of its own"), "{error}");
    assert_eq!(fs::read(&secret).unwrap(), b"secret");
}

#[test]
fn a_junction_reached_input_is_refused() {
    let s = setup();
    let target = s.tmp.path("target");
    fs::create_dir_all(&target).unwrap();
    fs::write(join(&target, "artifact"), "artifact").unwrap();
    junction(&PathBuf::from(&s.job).join("linked"), Path::new(&target));
    let directory = Directory::open(Path::new(&s.job)).unwrap();
    assert!(
        directory
            .trusted_input(&RelativePath::new("linked/artifact").unwrap(), 1024)
            .is_err()
    );
    assert!(Directory::open(&PathBuf::from(&s.job).join("linked")).is_err());
    assert_eq!(fs::read(join(&target, "artifact")).unwrap(), b"artifact");
}

#[test]
fn a_directory_guard_blocks_renaming_until_dropped() {
    let tmp = TempDir::new();
    let folder = PathBuf::from(tmp.path("pinned"));
    fs::create_dir_all(&folder).unwrap();
    let guard = Directory::open(&folder).unwrap();
    fs::write(folder.join("inside.txt"), "x").unwrap();
    let moved = PathBuf::from(tmp.path("pinned-next"));
    assert!(fs::rename(&folder, &moved).is_err());
    drop(guard);
    fs::rename(&folder, &moved).unwrap();
    assert_eq!(fs::read_to_string(moved.join("inside.txt")).unwrap(), "x");
}

#[test]
fn the_lock_is_refused_to_a_second_holder_and_given_after_the_first_lets_go() {
    let tmp = TempDir::new();
    let path = tmp.path("runner.lock");
    let first = platform::take_lock(&path).unwrap().unwrap();
    assert!(platform::take_lock(&path).unwrap().is_none());
    drop(first);
    let again = platform::take_lock(&path).unwrap();
    assert!(again.is_some());
}

#[test]
fn state_survives_a_round_trip_and_leaves_the_recording_alone() {
    let s = setup();
    let recording = join(&s.recordings, REC);
    let bytes = fs::read(&recording).unwrap();
    let metadata = fs::metadata(&recording).unwrap();
    let modified = metadata.modified().unwrap();
    let mtime = platform::mtime(&metadata);
    let size = metadata.len();

    assert!(s.system.load_state().unwrap().is_empty());
    assert_eq!(s.system.stat(REC).unwrap(), (size, mtime));
    let mut entries = Entries::new();
    entries.insert(
        REC.into(),
        Entry::new(Status::Transcribe, size, mtime, serde_json::json!({"x": "日本語"})),
    );
    s.system.save_state(&entries).unwrap();
    let loaded = s.system.load_state().unwrap();
    assert_eq!(loaded, entries);
    assert_eq!(s.system.stat(REC).unwrap(), (loaded[REC].size, loaded[REC].mtime));

    let mut later = entries.clone();
    later.get_mut(REC).unwrap().reason = "replaced".into();
    s.system.save_state(&later).unwrap();
    assert_eq!(s.system.load_state().unwrap(), later);

    s.system.discard_job(REC).unwrap();
    assert_eq!(fs::read(&recording).unwrap(), bytes);
    let after = fs::metadata(&recording).unwrap();
    assert_eq!(after.len(), size);
    assert_eq!(after.modified().unwrap(), modified);
    assert_eq!(platform::mtime(&after), mtime);
}

#[test]
fn a_regular_file_is_recognized_and_missing_or_other_entries_are_refused() {
    let s = setup();
    fs::write(join(&s.job, "regular.txt"), "x").unwrap();
    fs::create_dir_all(join(&s.job, "folder")).unwrap();
    let directory = Directory::open(Path::new(&s.job)).unwrap();
    assert!(
        directory
            .has_regular_file(&RelativePath::new("regular.txt").unwrap())
            .unwrap()
    );
    assert!(
        !directory
            .has_regular_file(&RelativePath::new("missing.txt").unwrap())
            .unwrap()
    );
    assert!(
        directory
            .has_regular_file(&RelativePath::new("folder").unwrap())
            .is_err()
    );
}

#[test]
fn the_skill_is_installed_whole_and_checked_file_by_file() {
    let tmp = TempDir::new();
    let dir = join(&tmp.path("share"), "meeting-report");
    assert!(skill::check(&dir).is_err());
    skill::install(&dir).unwrap();
    skill::check(&dir).unwrap();
    for file in skill::FILES {
        assert!(Path::new(&join(&dir, file.path)).is_file(), "{}", file.path);
    }
    let cache = join(&dir, "scripts/__pycache__");
    fs::create_dir_all(&cache).unwrap();
    fs::write(join(&cache, "probe.cpython-312.pyc"), b"cache").unwrap();
    skill::check(&dir).unwrap();
    fs::write(join(&dir, "scripts/probe.py"), b"changed").unwrap();
    let error = skill::check(&dir).unwrap_err().to_string();
    assert!(error.contains("scripts/probe.py"), "{error}");
    skill::install(&dir).unwrap();
    skill::check(&dir).unwrap();
    assert!(
        fs::symlink_metadata(&cache).is_err(),
        "the old skill was not replaced whole"
    );
    assert!(fs::symlink_metadata(format!("{dir}.new")).is_err());
    assert!(fs::symlink_metadata(format!("{dir}.old")).is_err());
    skill::remove(&dir).unwrap();
    assert!(fs::symlink_metadata(&dir).is_err());
    skill::remove(&dir).unwrap();

    let other = tmp.path("other");
    fs::create_dir_all(&other).unwrap();
    fs::write(join(&other, "kept"), b"kept").unwrap();
    junction(Path::new(&dir), Path::new(&other));
    assert!(skill::check(&dir).is_err());
    skill::install(&dir).unwrap();
    skill::check(&dir).unwrap();
    assert_eq!(fs::read(join(&other, "kept")).unwrap(), b"kept");
}

#[test]
fn running_program_fixture() {
    let Ok(ready) = std::env::var("MMR_RUNNING_PROGRAM_READY") else {
        return;
    };
    fs::write(ready, "ready").unwrap();
    let deadline = Instant::now() + Duration::from_secs(60);
    while Instant::now() < deadline {
        thread::sleep(Duration::from_millis(100));
    }
}

struct RunningProgram(Child);

impl RunningProgram {
    fn start(program: &Path, ready: &Path) -> RunningProgram {
        let current = std::env::current_exe().unwrap();
        fs::copy(&current, program).unwrap();
        let child = Command::new(program)
            .args(["--exact", "running_program_fixture", "--nocapture"])
            .env("MMR_RUNNING_PROGRAM_READY", ready)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .unwrap();
        let deadline = Instant::now() + Duration::from_secs(20);
        while !ready.exists() {
            assert!(Instant::now() < deadline, "the running fixture did not start");
            thread::sleep(Duration::from_millis(20));
        }
        RunningProgram(child)
    }

    fn is_running(&mut self) -> bool {
        self.0.try_wait().unwrap().is_none()
    }
}

impl Drop for RunningProgram {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

fn run_settings_path(args: &[&str], home: &str, local: &str) -> PathBuf {
    let value = if let Some(at) = args.iter().position(|arg| *arg == "--config") {
        args.get(at + 1).expect("--config needs a value").to_string()
    } else if let Some(value) = args.iter().find_map(|arg| arg.strip_prefix("--config=")) {
        value.to_string()
    } else {
        return Path::new(local).join("MeetingMinutesRunner").join("config.json");
    };
    let path = PathBuf::from(value);
    if path.is_absolute() {
        path
    } else {
        Path::new(home).join(path)
    }
}

fn run_cli(args: &[&str], home: &str, local: &str, temp: &str) -> std::process::Output {
    // A real install without --no-autostart writes the person's Run key and starts the watcher. Tests that
    // need the installation with the logon entry and the loop use the in-memory port in the library tests.
    assert!(
        args.first() != Some(&"install") || args.contains(&"--no-autostart"),
        "tests must run install with --no-autostart: {args:?}"
    );
    // A command that processes a recording must not leave notifications on: on Windows that would show a real
    // toast. Read the settings file the command will use before starting it.
    if matches!(args.first(), Some(&"run") | Some(&"run-one")) {
        let path = run_settings_path(args, home, local);
        let text = fs::read_to_string(&path)
            .unwrap_or_else(|error| panic!("cannot read settings {} before starting: {error}", path.display()));
        let settings: serde_json::Value = serde_json::from_str(&text)
            .unwrap_or_else(|error| panic!("cannot parse settings {}: {error}", path.display()));
        assert_eq!(
            settings.get("notify"),
            Some(&serde_json::json!(false)),
            "tests must set \"notify\": false in {} before running recordings",
            path.display()
        );
    }
    Command::new(env!("CARGO_BIN_EXE_meeting-minutes-runner"))
        .args(args)
        .current_dir(home)
        .env("USERPROFILE", home)
        .env("LOCALAPPDATA", local)
        .env("TEMP", temp)
        .env("TMP", temp)
        .env("MMR_TEST_WATCHER_UNARMED", "1")
        .env(
            "MMR_TEST_PROFILE",
            format!("MeetingMinutesRunner.Test.cli.{}", std::process::id()),
        )
        .output()
        .unwrap()
}

#[test]
fn the_run_helper_refuses_notifications_that_are_not_off() {
    let tmp = TempDir::new();
    let home = tmp.path("home");
    let local = tmp.path("local");
    let temp = tmp.path("temp");
    for folder in [&home, &local, &temp] {
        fs::create_dir_all(folder).unwrap();
    }
    let support = join(&local, "MeetingMinutesRunner");
    fs::create_dir_all(&support).unwrap();
    fs::write(join(&support, "config.json"), r#"{"notify": true}"#).unwrap();
    let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| run_cli(&["run"], &home, &local, &temp)));
    assert!(result.is_err(), "run_cli started a recording command with notify on");
}

fn leftover_files(support: &str) -> Vec<PathBuf> {
    match fs::read_dir(support) {
        Ok(entries) => entries
            .filter_map(|entry| entry.ok())
            .filter(|entry| entry.file_name().to_string_lossy().contains("leftover"))
            .map(|entry| entry.path())
            .collect(),
        Err(_) => Vec::new(),
    }
}

fn unavailable_temp() -> String {
    for letter in ('A'..='Z').rev() {
        let root = format!("{letter}:\\");
        if !Path::new(&root).exists() {
            return format!("{letter}:\\mmr-no-such-temp");
        }
    }
    panic!("every drive letter exists");
}

#[test]
fn start_loop_launcher() {
    let Ok(marker) = std::env::var("MMR_START_LOOP_FIXTURE") else {
        return;
    };
    assert_eq!(marker, "1");
    let watch = env!("CARGO_BIN_EXE_meeting-minutes-runner-watch");
    let lock = platform::windows::watch_lock_path();
    let support = platform::windows::support_dir();
    platform::windows::watch::start_loop(watch, &lock, &support).unwrap();
}

struct WatchLoopGuard {
    lock: String,
    event: String,
}

impl Drop for WatchLoopGuard {
    fn drop(&mut self) {
        let _ = platform::windows::watch::end_loop(&self.lock, &self.event, Duration::from_secs(10));
    }
}

#[test]
fn a_process_with_piped_output_starts_the_loop_and_ends_while_the_loop_runs() {
    let tmp = TempDir::new();
    let local = tmp.path("local");
    let home = tmp.path("home");
    let temp = tmp.path("temp");
    for folder in [&local, &home, &temp] {
        fs::create_dir_all(folder).unwrap();
    }
    let support = join(&local, "MeetingMinutesRunner");
    let lock = join(&support, "watch.lock");
    let guard = WatchLoopGuard {
        lock: lock.clone(),
        event: platform::windows::watch::event_name(&support),
    };
    let launcher = tmp.path("launcher.exe");
    fs::copy(std::env::current_exe().unwrap(), &launcher).unwrap();
    let mut child = Command::new(&launcher)
        .args(["--exact", "start_loop_launcher", "--nocapture"])
        .env("MMR_START_LOOP_FIXTURE", "1")
        .env("LOCALAPPDATA", &local)
        .env("USERPROFILE", &home)
        .env("TEMP", &temp)
        .env("TMP", &temp)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .unwrap();
    let mut stdout = child.stdout.take().unwrap();
    let status = child.wait().unwrap();
    assert!(status.success(), "the launcher failed: {status}");
    let (tx, rx) = mpsc::channel();
    let reader = thread::spawn(move || {
        let mut bytes = Vec::new();
        let _ = stdout.read_to_end(&mut bytes);
        let _ = tx.send(bytes);
    });
    let result = rx.recv_timeout(Duration::from_secs(5));
    let running = platform::windows::watch::loop_running(&lock).unwrap();
    drop(guard);
    let _ = reader.join();
    assert!(
        result.is_ok(),
        "reading the launcher's output pipe to its end did not return while the loop ran"
    );
    assert!(running, "the loop was not running while the pipe was read");
}

#[test]
fn the_loop_does_not_hold_the_folder_it_was_started_from() {
    let tmp = TempDir::new();
    let local = tmp.path("local");
    let home = tmp.path("home");
    let temp = tmp.path("temp");
    let checkout = tmp.path("checkout");
    for folder in [&local, &home, &temp, &checkout] {
        fs::create_dir_all(folder).unwrap();
    }
    let support = join(&local, "MeetingMinutesRunner");
    let lock = join(&support, "watch.lock");
    let guard = WatchLoopGuard {
        lock: lock.clone(),
        event: platform::windows::watch::event_name(&support),
    };
    let launcher = tmp.path("launcher.exe");
    fs::copy(std::env::current_exe().unwrap(), &launcher).unwrap();
    let mut child = Command::new(&launcher)
        .args(["--exact", "start_loop_launcher", "--nocapture"])
        .current_dir(&checkout)
        .env("MMR_START_LOOP_FIXTURE", "1")
        .env("LOCALAPPDATA", &local)
        .env("USERPROFILE", &home)
        .env("TEMP", &temp)
        .env("TMP", &temp)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .unwrap();
    let status = child.wait().unwrap();
    assert!(status.success(), "the launcher failed: {status}");
    assert!(
        platform::windows::watch::loop_running(&lock).unwrap(),
        "the loop was not running"
    );
    fs::remove_dir(&checkout).expect("the loop holds the folder start_loop was called from");
    drop(guard);
}

#[test]
fn a_running_installed_program_can_be_uninstalled_and_replaced_by_install() {
    let tmp = TempDir::new();
    let home = tmp.path("home");
    let local = join(&home, "AppData/Local");
    let temp = unavailable_temp();
    let recordings = tmp.path("rec");
    for folder in [&home, &local, &recordings] {
        fs::create_dir_all(folder).unwrap();
    }
    let venv_python = join(&home, ".cache/meeting-report/venv/Scripts/python.exe");
    fs::create_dir_all(Path::new(&venv_python).parent().unwrap()).unwrap();
    fs::write(&venv_python, "fixture").unwrap();
    let program = join(&local, "MeetingMinutesRunner/bin/meeting-minutes-runner.exe");
    let ready = tmp.path("running.ready");

    let install = run_cli(
        &[
            "install",
            "--transcription-only",
            "--no-autostart",
            "--recordings",
            &recordings,
            "--venv-python",
            &venv_python,
        ],
        &home,
        &local,
        &temp,
    );
    assert!(
        install.status.success(),
        "{}{}",
        String::from_utf8_lossy(&install.stdout),
        String::from_utf8_lossy(&install.stderr)
    );

    let mut running = RunningProgram::start(Path::new(&program), Path::new(&ready));
    let uninstall = run_cli(&["uninstall"], &home, &local, &temp);
    let output = format!(
        "{}{}",
        String::from_utf8_lossy(&uninstall.stdout),
        String::from_utf8_lossy(&uninstall.stderr)
    );
    assert!(uninstall.status.success(), "{output}");
    assert!(
        fs::symlink_metadata(&program).is_err(),
        "the installed path was not freed"
    );
    let support = join(&local, "MeetingMinutesRunner");
    assert!(
        fs::symlink_metadata(join(&support, "bin")).is_err(),
        "the empty bin folder stays: {output}"
    );
    let leftovers = leftover_files(&support);
    assert_eq!(leftovers.len(), 1, "expected one leftover in {support}: {output}");
    let leftover = &leftovers[0];
    assert!(leftover.is_file());
    assert!(output.contains(&leftover.to_string_lossy().into_owned()), "{output}");
    assert!(output.contains("stays"), "{output}");
    assert!(
        output.contains("can be deleted once this command has ended"),
        "{output}"
    );
    assert!(running.is_running(), "uninstall ended the running program");
    drop(running);

    let config_path = join(&local, "MeetingMinutesRunner/config.json");
    let mut config: serde_json::Value = serde_json::from_str(&fs::read_to_string(&config_path).unwrap()).unwrap();
    config["generate"] = serde_json::json!(true);
    fs::write(&config_path, serde_json::to_string_pretty(&config).unwrap()).unwrap();
    let install = run_cli(
        &["install", "--transcription-only", "--no-autostart"],
        &home,
        &local,
        &temp,
    );
    let output = format!(
        "{}{}",
        String::from_utf8_lossy(&install.stdout),
        String::from_utf8_lossy(&install.stderr)
    );
    assert!(install.status.success(), "{output}");
    assert!(output.contains("Changed \"generate\" to false"), "{output}");
    assert!(output.contains("--transcription-only"), "{output}");
    let config: serde_json::Value = serde_json::from_str(&fs::read_to_string(&config_path).unwrap()).unwrap();
    assert_eq!(config["generate"], serde_json::json!(false));
    assert!(
        leftovers.iter().all(|leftover| fs::symlink_metadata(leftover).is_err()),
        "the next install did not remove the leftover: {output}"
    );
    assert!(leftover_files(&support).is_empty(), "{output}");

    let mut running = RunningProgram::start(Path::new(&program), Path::new(&ready));
    let install = run_cli(
        &["install", "--transcription-only", "--no-autostart"],
        &home,
        &local,
        &temp,
    );
    assert!(
        install.status.success(),
        "{}{}",
        String::from_utf8_lossy(&install.stdout),
        String::from_utf8_lossy(&install.stderr)
    );
    assert!(Path::new(&program).is_file(), "the new program was not installed");
    assert_eq!(
        fs::read(&program).unwrap(),
        fs::read(env!("CARGO_BIN_EXE_meeting-minutes-runner")).unwrap(),
        "the new program was not the one built"
    );
    assert_eq!(
        leftover_files(&support).len(),
        1,
        "the replaced program was not moved aside"
    );
    assert!(running.is_running(), "install ended the running program");
    drop(running);

    let install = run_cli(
        &["install", "--transcription-only", "--no-autostart"],
        &home,
        &local,
        &temp,
    );
    assert!(
        install.status.success(),
        "{}{}",
        String::from_utf8_lossy(&install.stdout),
        String::from_utf8_lossy(&install.stderr)
    );
    assert!(
        leftover_files(&support).is_empty(),
        "the next install kept the leftover"
    );
}

fn tree_snapshot(root: &Path) -> Vec<(String, Option<u64>)> {
    fn visit(root: &Path, dir: &Path, out: &mut Vec<(String, Option<u64>)>) {
        let Ok(entries) = fs::read_dir(dir) else {
            return;
        };
        for entry in entries.flatten() {
            let path = entry.path();
            let relative = path.strip_prefix(root).unwrap().to_string_lossy().replace('\\', "/");
            let metadata = fs::symlink_metadata(&path).unwrap();
            if metadata.is_dir() {
                out.push((relative, None));
                visit(root, &path, out);
            } else {
                out.push((relative, Some(metadata.len())));
            }
        }
    }
    let mut out = Vec::new();
    visit(root, root, &mut out);
    out.sort();
    out
}

fn registry_run_snapshot() -> (Option<i32>, Vec<u8>) {
    let out = Command::new("reg")
        .args(["query", r"HKCU\Software\Microsoft\Windows\CurrentVersion\Run"])
        .output()
        .unwrap();
    let mut bytes = out.stdout;
    bytes.extend_from_slice(&out.stderr);
    (out.status.code(), bytes)
}

fn watcher_process_snapshot() -> Vec<u8> {
    let out = Command::new("tasklist")
        .args([
            "/FI",
            "IMAGENAME eq meeting-minutes-runner-watch.exe",
            "/FO",
            "CSV",
            "/NH",
        ])
        .output()
        .unwrap();
    out.stdout
}

fn compile_setup_standin(tmp: &TempDir) -> String {
    let fixture = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/setup-assistant-stand-in.rs");
    let exe = tmp.path("standin/meeting-assistant.exe");
    fs::create_dir_all(Path::new(&exe).parent().unwrap()).unwrap();
    let rustc = std::env::var("RUSTC")
        .ok()
        .or_else(|| platform::which("rustc"))
        .unwrap_or_else(|| "rustc".into());
    let run = Command::new(rustc)
        .args(["--edition=2021"])
        .arg(&fixture)
        .arg("-o")
        .arg(&exe)
        .output()
        .unwrap();
    assert!(
        run.status.success(),
        "{}{}",
        String::from_utf8_lossy(&run.stdout),
        String::from_utf8_lossy(&run.stderr)
    );
    exe
}

fn run_setup_cli(
    args: &[&str],
    home: &str,
    local: &str,
    temp: &str,
    path: &str,
    marker: &str,
    recordings: &str,
) -> std::process::Output {
    Command::new(env!("CARGO_BIN_EXE_meeting-minutes-runner"))
        .arg("setup")
        .args(args)
        .current_dir(home)
        .env("USERPROFILE", home)
        .env("HOME", home)
        .env("LOCALAPPDATA", local)
        .env("TEMP", temp)
        .env("TMP", temp)
        .env("PATH", path)
        .env("MMR_TEST_WATCHER_UNARMED", "1")
        .env(
            "MMR_TEST_PROFILE",
            format!("MeetingMinutesRunner.Test.setup.{}", std::process::id()),
        )
        .env("MMR_SETUP_ASSISTANT_MARKER", marker)
        .env("MMR_SETUP_RECORDINGS", recordings)
        .output()
        .unwrap()
}

fn output_text(output: &std::process::Output) -> String {
    format!(
        "{}{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    )
}

#[test]
fn setup_checks_then_installs_without_arming_while_tools_are_missing() {
    let tmp = TempDir::new();
    let home = tmp.path("home");
    let local = tmp.path("local");
    let temp = tmp.path("temp");
    let tools = tmp.path("tools");
    for folder in [&home, &local, &temp, &tools] {
        fs::create_dir_all(folder).unwrap();
    }
    let standin = compile_setup_standin(&tmp);
    let marker = tmp.path("assistant-marker.txt");
    let recordings = tmp.path("recordings");
    fs::create_dir_all(&recordings).unwrap();
    let support = join(&local, "MeetingMinutesRunner");
    let registry_before = registry_run_snapshot();
    let watchers_before = watcher_process_snapshot();
    let before_check = tree_snapshot(&tmp.0);

    // --check only looks: no marker, support folder, config, skill, log, receipt or process.
    let check = run_setup_cli(
        &["--check", "--assistant", &standin],
        &home,
        &local,
        &temp,
        &tools,
        &marker,
        &recordings,
    );
    let check_text = output_text(&check);
    assert_eq!(check.status.code(), Some(2), "{check_text}");
    assert!(check_text.contains("missing recorder:"), "{check_text}");
    assert!(check_text.contains("missing recordings:"), "{check_text}");
    assert!(
        check_text.contains("set \"recordings\" in the settings, or \"meeting_assistant\" for a recorder elsewhere"),
        "{check_text}"
    );
    assert!(check_text.contains("missing ffmpeg:"), "{check_text}");
    assert!(!Path::new(&marker).exists(), "check ran the recorder installer");
    assert!(!Path::new(&support).exists(), "check wrote the support folder");
    assert_eq!(tree_snapshot(&tmp.0), before_check, "setup --check changed files");
    assert_eq!(registry_run_snapshot(), registry_before);
    assert_eq!(watcher_process_snapshot(), watchers_before);

    // Apply runs the stand-in once, installs the runner without autostart, and waits for the tools.
    let first = run_setup_cli(
        &["--assistant", &standin],
        &home,
        &local,
        &temp,
        &tools,
        &marker,
        &recordings,
    );
    let first_text = output_text(&first);
    assert_eq!(first.status.code(), Some(2), "{first_text}");
    assert_eq!(fs::read_to_string(&marker).unwrap_or_default(), "install\n");
    let installed_recorder = join(&local, "Programs/MeetingAssistant/meeting-assistant.exe");
    assert_eq!(
        fs::read(&installed_recorder).unwrap(),
        fs::read(&standin).unwrap(),
        "the stand-in recorder did not copy itself to the installed path"
    );
    assert!(first_text.contains("ready recorder:"), "{first_text}");
    assert!(first_text.contains("ready runner:"), "{first_text}");
    assert!(first_text.contains("ready recordings:"), "{first_text}");
    assert!(first_text.contains(&recordings), "{first_text}");
    assert!(first_text.contains("missing ffmpeg:"), "{first_text}");
    assert!(first_text.contains("missing python:"), "{first_text}");
    assert!(first_text.contains("missing watcher:"), "{first_text}");
    let config_path = join(&support, "config.json");
    let config: serde_json::Value =
        serde_json::from_str(&fs::read_to_string(&config_path).expect("setup wrote settings")).unwrap();
    assert_eq!(config["generate"], serde_json::json!(false));
    assert!(config.get("recordings").is_none(), "setup wrote recordings: {config}");
    assert!(Path::new(&join(&support, "meeting-report/scripts/setup.py")).is_file());
    assert_eq!(
        fs::read(join(&support, "bin/meeting-minutes-runner.exe")).unwrap(),
        fs::read(env!("CARGO_BIN_EXE_meeting-minutes-runner")).unwrap()
    );
    assert_eq!(
        fs::read(join(&support, "bin/meeting-minutes-runner-watch.exe")).unwrap(),
        fs::read(env!("CARGO_BIN_EXE_meeting-minutes-runner-watch")).unwrap()
    );
    assert_eq!(
        fs::read(join(&support, "bin/meeting-minutes.exe")).unwrap(),
        fs::read(env!("CARGO_BIN_EXE_meeting-minutes")).unwrap()
    );
    assert!(
        !Path::new(&join(&support, "logs")).exists(),
        "setup wrote logs while waiting"
    );
    let registry_after_first = registry_run_snapshot();
    assert_eq!(registry_after_first, registry_before, "setup wrote the Run key");
    let run_text = String::from_utf8_lossy(&registry_after_first.1).to_lowercase();
    assert!(
        !run_text.contains(&local.to_lowercase()),
        "setup wrote a logon entry for the temporary account: {run_text}"
    );
    assert_eq!(watcher_process_snapshot(), watchers_before, "setup started a watcher");
    let config_bytes = fs::read(&config_path).unwrap();
    let installed_program = join(&support, "bin/meeting-minutes-runner.exe");
    let installed_modified = fs::metadata(&installed_program).unwrap().modified().unwrap();

    // A second apply changes nothing that is ready and does not run the stand-in again.
    let second = run_setup_cli(
        &["--assistant", &standin],
        &home,
        &local,
        &temp,
        &tools,
        &marker,
        &recordings,
    );
    let second_text = output_text(&second);
    assert_eq!(second.status.code(), Some(2), "{second_text}");
    assert_eq!(
        fs::read_to_string(&marker).unwrap_or_default(),
        "install\n",
        "the stand-in recorder installer ran twice"
    );
    assert_eq!(fs::read(&config_path).unwrap(), config_bytes);
    assert_eq!(
        fs::metadata(&installed_program).unwrap().modified().unwrap(),
        installed_modified,
        "the second apply rewrote the installed runner"
    );
    assert_eq!(registry_run_snapshot(), registry_before);
    assert_eq!(watcher_process_snapshot(), watchers_before);

    // A removed recorder is not ready and setup installs it again.
    fs::remove_file(&installed_recorder).unwrap();
    let removed_check = run_setup_cli(
        &["--check", "--assistant", &standin],
        &home,
        &local,
        &temp,
        &tools,
        &marker,
        &recordings,
    );
    let removed_check_text = output_text(&removed_check);
    assert_eq!(removed_check.status.code(), Some(2), "{removed_check_text}");
    assert!(removed_check_text.contains("missing recorder:"), "{removed_check_text}");
    assert!(
        !Path::new(&installed_recorder).exists(),
        "check reinstalled the recorder"
    );
    assert_eq!(fs::read_to_string(&marker).unwrap_or_default(), "install\n");
    let reinstall = run_setup_cli(
        &["--assistant", &standin],
        &home,
        &local,
        &temp,
        &tools,
        &marker,
        &recordings,
    );
    let reinstall_text = output_text(&reinstall);
    assert_eq!(reinstall.status.code(), Some(2), "{reinstall_text}");
    assert_eq!(
        fs::read_to_string(&marker).unwrap_or_default(),
        "install\ninstall\n",
        "setup did not rerun the stand-in after the recorder was removed"
    );
    assert_eq!(
        fs::read(&installed_recorder).unwrap(),
        fs::read(&standin).unwrap(),
        "setup did not restore the installed recorder"
    );
    assert_eq!(fs::read(&config_path).unwrap(), config_bytes);
    assert_eq!(registry_run_snapshot(), registry_before);
    assert_eq!(watcher_process_snapshot(), watchers_before);
}

#[test]
fn a_junction_below_a_root_is_refused_for_publication_inputs_and_parents() {
    let tmp = TempDir::new();
    let root = PathBuf::from(tmp.path("root"));
    let outside = PathBuf::from(tmp.path("outside"));
    fs::create_dir_all(&root).unwrap();
    fs::create_dir_all(&outside).unwrap();
    fs::write(outside.join("kept.txt"), b"kept").unwrap();
    junction(&root.join("linked"), &outside);
    let artifact = tmp.path("artifact.html");
    fs::write(&artifact, b"report").unwrap();
    let directory = Directory::open(&root).unwrap();
    assert!(
        directory
            .trusted_input(&RelativePath::new("linked/kept.txt").unwrap(), 1024)
            .is_err()
    );
    let error = directory
        .publish(
            &RelativePath::new("linked/report.html").unwrap(),
            "artifact-1-2-3",
            fs::File::open(&artifact).unwrap(),
            6,
        )
        .unwrap_err();
    assert!(error.to_string().contains("link"), "{error}");
    assert!(
        directory
            .ensure_relative_parents(&RelativePath::new("linked/sub/report.html").unwrap())
            .is_err()
    );
    assert!(Directory::open(&root.join("linked")).is_err());
    assert!(!outside.join("report.html").exists());
    assert!(!outside.join("sub").exists());
    assert_eq!(fs::read(outside.join("kept.txt")).unwrap(), b"kept");
}

// Needs Developer Mode or the right to create symbolic links; run with: cargo test -- --ignored a_symbolic_link_below_a_root_is_refused_for_publication_inputs_and_parents
#[test]
#[ignore]
fn a_symbolic_link_below_a_root_is_refused_for_publication_inputs_and_parents() {
    let tmp = TempDir::new();
    let root = PathBuf::from(tmp.path("root"));
    let outside = PathBuf::from(tmp.path("outside"));
    fs::create_dir_all(&root).unwrap();
    fs::create_dir_all(&outside).unwrap();
    fs::write(outside.join("kept.txt"), b"kept").unwrap();
    std::os::windows::fs::symlink_dir(&outside, root.join("linked")).unwrap();
    let artifact = tmp.path("artifact.html");
    fs::write(&artifact, b"report").unwrap();
    let directory = Directory::open(&root).unwrap();
    assert!(
        directory
            .trusted_input(&RelativePath::new("linked/kept.txt").unwrap(), 1024)
            .is_err()
    );
    let error = directory
        .publish(
            &RelativePath::new("linked/report.html").unwrap(),
            "artifact-1-2-3",
            fs::File::open(&artifact).unwrap(),
            6,
        )
        .unwrap_err();
    assert!(error.to_string().contains("link"), "{error}");
    assert!(
        directory
            .ensure_relative_parents(&RelativePath::new("linked/sub/report.html").unwrap())
            .is_err()
    );
    assert!(Directory::open(&root.join("linked")).is_err());
    assert!(!outside.join("report.html").exists());
    assert!(!outside.join("sub").exists());
    assert_eq!(fs::read(outside.join("kept.txt")).unwrap(), b"kept");
}

#[test]
fn reports_and_recording_copies_are_placed_with_retries_and_idempotent_cleanup() {
    let tmp = TempDir::new();
    let archive = PathBuf::from(tmp.path("archive"));
    fs::create_dir_all(&archive).unwrap();
    let artifact = tmp.path("artifact.html");
    fs::write(&artifact, b"report").unwrap();
    let directory = Directory::open(&archive).unwrap();
    let report = RelativePath::new("minutes.html").unwrap();
    let report_id = "artifact-1-2-3";
    directory
        .publish(&report, report_id, fs::File::open(&artifact).unwrap(), 6)
        .unwrap();
    assert_eq!(fs::read(archive.join("minutes.html")).unwrap(), b"report");
    assert!(archive.join(".mmr-artifact-1-2-3").is_file());
    assert!(!archive.join(".mmr-copy-artifact-1-2-3").exists());

    // A retry after the link recognizes its own target without copying the changed source again.
    fs::write(&artifact, b"SECOND").unwrap();
    directory
        .publish(&report, report_id, fs::File::open(&artifact).unwrap(), 6)
        .unwrap();
    assert_eq!(fs::read(archive.join("minutes.html")).unwrap(), b"report");

    fs::write(archive.join("existing.html"), b"existing report").unwrap();
    let existing = RelativePath::new("existing.html").unwrap();
    let error = directory
        .publish(&existing, "artifact-1-2-4", fs::File::open(&artifact).unwrap(), 6)
        .unwrap_err();
    assert!(error.to_string().contains("already exists"), "{error}");
    assert_eq!(fs::read(archive.join("existing.html")).unwrap(), b"existing report");

    let recordings = PathBuf::from(tmp.path("recordings"));
    fs::create_dir_all(&recordings).unwrap();
    let source = recordings.join("recording.mp4");
    let original = b"recording bytes";
    fs::write(&source, original).unwrap();
    let before = fs::metadata(&source).unwrap();
    let size = before.len();
    let time = platform::mtime(&before);
    let copy = RelativePath::new("recording.mp4").unwrap();
    let linked_recording = recordings.join("recording-second.mp4");
    std::fs::hard_link(&source, &linked_recording).unwrap();
    let recordings_directory = Directory::open(&recordings).unwrap();
    let error = recordings_directory.trusted_input(&copy, u64::MAX).unwrap_err();
    assert!(error.to_string().contains("not a regular file of its own"), "{error}");
    drop(recordings_directory);
    fs::remove_file(&linked_recording).unwrap();
    let copy_id = "artifact-1-2-3-recording";
    directory
        .publish_recording(&copy, copy_id, fs::File::open(&source).unwrap(), size, time)
        .unwrap();
    let copied = fs::read(archive.join("recording.mp4")).unwrap();
    assert_eq!(sha256_hex(&copied), sha256_hex(original));
    directory
        .publish_recording(&copy, copy_id, fs::File::open(&source).unwrap(), size, time)
        .unwrap();
    assert_eq!(
        sha256_hex(&fs::read(archive.join("recording.mp4")).unwrap()),
        sha256_hex(original)
    );
    assert!(!archive.join(".mmr-copy-artifact-1-2-3-recording").exists());
    let after = fs::metadata(&source).unwrap();
    assert_eq!(after.len(), size);
    assert_eq!(platform::mtime(&after), time);
    assert_eq!(after.modified().unwrap(), before.modified().unwrap());
    assert_eq!(fs::read(&source).unwrap(), original);

    directory.clean_publication(&report, report_id, true).unwrap();
    directory.clean_publication(&report, report_id, true).unwrap();
    assert!(!archive.join(".mmr-artifact-1-2-3").exists());
    assert_eq!(fs::read(archive.join("minutes.html")).unwrap(), b"report");
    directory.clean_publication(&copy, copy_id, true).unwrap();
    directory.clean_publication(&copy, copy_id, true).unwrap();
    assert!(!archive.join(".mmr-artifact-1-2-3-recording").exists());
    assert_eq!(
        sha256_hex(&fs::read(archive.join("recording.mp4")).unwrap()),
        sha256_hex(original)
    );
}

// --- Windows AppContainer confinement ---

static PROFILE_COUNTER: AtomicU32 = AtomicU32::new(0);

struct ProfileGuard(String);

impl Drop for ProfileGuard {
    fn drop(&mut self) {
        let _ = confinement::delete_profile(&self.0);
    }
}

struct TestProfile {
    profile: Profile,
    _guard: ProfileGuard,
}

impl TestProfile {
    fn new(tag: &str) -> TestProfile {
        let count = PROFILE_COUNTER.fetch_add(1, Ordering::Relaxed);
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap_or_default()
            .as_nanos();
        let stamp = (nanos & 0xffff_ffff) as u32;
        let name = format!(
            "MeetingMinutesRunner.Test.{tag}.{:x}.{stamp:x}.{count:x}",
            std::process::id()
        );
        let guard = ProfileGuard(name.clone());
        let profile = confinement::create_profile(&name).expect("creating a temporary test profile");
        TestProfile { profile, _guard: guard }
    }
}

struct CleanupFile(PathBuf);

impl Drop for CleanupFile {
    fn drop(&mut self) {
        let _ = fs::remove_file(&self.0);
    }
}

fn system32(name: &str) -> PathBuf {
    let root = std::env::var_os("SystemRoot").unwrap_or_else(|| OsString::from(r"C:\Windows"));
    PathBuf::from(root).join("System32").join(name)
}

fn home_folder() -> PathBuf {
    std::env::var_os("USERPROFILE")
        .map(PathBuf::from)
        .or_else(std::env::home_dir)
        .expect("home folder")
}

fn os(text: &str) -> OsString {
    OsString::from(text)
}

fn run_program(
    profile: &Profile,
    program: PathBuf,
    arguments: Vec<OsString>,
    cwd: &Path,
    environment: Vec<(OsString, OsString)>,
    timeout: Duration,
) -> meeting_minutes_runner::error::Result<Option<platform::Completed>> {
    let command = ConfinedCommand {
        program,
        arguments,
        working_directory: cwd.to_path_buf(),
        environment,
    };
    confinement::run_confined(profile, &command, &[], timeout, &|| false)
}

fn run_cmd(
    profile: &Profile,
    cwd: &Path,
    tokens: Vec<OsString>,
    environment: Vec<(OsString, OsString)>,
    timeout: Duration,
) -> meeting_minutes_runner::error::Result<Option<platform::Completed>> {
    let mut arguments = vec![os("/D"), os("/C")];
    arguments.extend(tokens);
    run_program(profile, system32("cmd.exe"), arguments, cwd, environment, timeout)
}

fn output_of(completed: &platform::Completed) -> String {
    format!(
        "{}{}",
        String::from_utf8_lossy(&completed.stdout),
        String::from_utf8_lossy(&completed.stderr)
    )
}

fn granted_folder(tmp: &TempDir, profile: &Profile, access: GrantAccess) -> PathBuf {
    let folder = tmp.path("work");
    fs::create_dir_all(&folder).unwrap();
    confinement::add_grant(Path::new(&folder), profile.sid(), access).unwrap();
    PathBuf::from(folder)
}

fn lock_is_free(path: &Path) -> bool {
    let deadline = Instant::now() + Duration::from_secs(5);
    loop {
        match fs::OpenOptions::new().read(true).write(true).share_mode(0).open(path) {
            Ok(_) => return true,
            Err(_) if Instant::now() < deadline => thread::sleep(Duration::from_millis(20)),
            Err(_) => return false,
        }
    }
}

#[test]
fn confined_granted_folder_is_readable_and_writable() {
    let tmp = TempDir::new();
    let test = TestProfile::new("grant");
    let work = granted_folder(&tmp, &test.profile, GrantAccess::ReadWriteCreateDelete);
    let readable = work.join("readable.txt");
    fs::write(&readable, "granted-readable").unwrap();
    let out = run_cmd(
        &test.profile,
        &work,
        vec![os("type"), readable.into_os_string()],
        vec![],
        Duration::from_secs(15),
    )
    .unwrap()
    .expect("the command exits");
    assert_eq!(out.code, 0, "{}", output_of(&out));
    assert!(String::from_utf8_lossy(&out.stdout).contains("granted-readable"));
    let created = work.join("created.txt");
    let out = run_cmd(
        &test.profile,
        &work,
        vec![os("echo"), os("written"), os(">"), created.clone().into_os_string()],
        vec![],
        Duration::from_secs(15),
    )
    .unwrap()
    .expect("the command exits");
    assert_eq!(out.code, 0, "{}", output_of(&out));
    assert_eq!(fs::read_to_string(&created).unwrap().trim(), "written");
}

#[test]
fn confined_read_only_grant_is_readable_but_not_writable() {
    let tmp = TempDir::new();
    let test = TestProfile::new("readonly");
    let work = granted_folder(&tmp, &test.profile, GrantAccess::ReadExecute);
    let readable = work.join("readable.txt");
    fs::write(&readable, "read-only-content").unwrap();
    let out = run_cmd(
        &test.profile,
        &work,
        vec![os("type"), readable.into_os_string()],
        vec![],
        Duration::from_secs(15),
    )
    .unwrap()
    .expect("the command exits");
    assert_eq!(out.code, 0, "{}", output_of(&out));
    assert!(String::from_utf8_lossy(&out.stdout).contains("read-only-content"));
    let created = work.join("created.txt");
    let out = run_cmd(
        &test.profile,
        &work,
        vec![os("echo"), os("denied"), os(">"), created.clone().into_os_string()],
        vec![],
        Duration::from_secs(15),
    )
    .unwrap()
    .expect("the command exits");
    assert_ne!(out.code, 0, "{}", output_of(&out));
    assert!(!created.exists());
}

#[test]
fn confined_home_canary_is_not_readable() {
    let tmp = TempDir::new();
    let test = TestProfile::new("canary");
    let work = granted_folder(&tmp, &test.profile, GrantAccess::ReadExecute);
    let home = home_folder();
    fs::create_dir_all(&home).unwrap();
    let canary = home.join(format!(
        ".mmr-confined-canary-{}-{}",
        std::process::id(),
        PROFILE_COUNTER.fetch_add(1, Ordering::Relaxed)
    ));
    let _cleanup = CleanupFile(canary.clone());
    let secret = "canary-content-must-stay-private";
    fs::write(&canary, secret).unwrap();
    let out = run_cmd(
        &test.profile,
        &work,
        vec![os("type"), canary.into_os_string()],
        vec![],
        Duration::from_secs(15),
    )
    .unwrap()
    .expect("the command exits");
    assert_ne!(out.code, 0, "{}", output_of(&out));
    assert!(!output_of(&out).contains(secret));
}

#[test]
fn confined_ungranted_folder_is_not_readable() {
    let tmp = TempDir::new();
    let test = TestProfile::new("ungranted");
    let work = granted_folder(&tmp, &test.profile, GrantAccess::ReadExecute);
    let ungranted = tmp.path("ungranted");
    fs::create_dir_all(&ungranted).unwrap();
    let secret = tmp.path("ungranted/secret.txt");
    let content = "ungranted-content-must-stay-private";
    fs::write(&secret, content).unwrap();
    let out = run_cmd(
        &test.profile,
        &work,
        vec![os("type"), OsString::from(secret)],
        vec![],
        Duration::from_secs(15),
    )
    .unwrap()
    .expect("the command exits");
    assert_ne!(out.code, 0, "{}", output_of(&out));
    assert!(!output_of(&out).contains(content));
}

#[test]
fn confined_outside_is_not_writable() {
    let tmp = TempDir::new();
    let test = TestProfile::new("outside");
    let work = granted_folder(&tmp, &test.profile, GrantAccess::ReadExecute);
    let ungranted = tmp.path("ungranted");
    fs::create_dir_all(&ungranted).unwrap();
    let outside = tmp.path("ungranted/written.txt");
    let out = run_cmd(
        &test.profile,
        &work,
        vec![os("echo"), os("nope"), os(">"), OsString::from(outside.clone())],
        vec![],
        Duration::from_secs(15),
    )
    .unwrap()
    .expect("the command exits");
    assert_ne!(out.code, 0, "{}", output_of(&out));
    assert!(!Path::new(&outside).exists());
    let root_write = tmp.path("written.txt");
    let out = run_cmd(
        &test.profile,
        &work,
        vec![os("echo"), os("nope"), os(">"), OsString::from(root_write.clone())],
        vec![],
        Duration::from_secs(15),
    )
    .unwrap()
    .expect("the command exits");
    assert_ne!(out.code, 0, "{}", output_of(&out));
    assert!(!Path::new(&root_write).exists());
}

#[test]
fn confined_curl_cannot_reach_example_com() {
    let tmp = TempDir::new();
    let test = TestProfile::new("curl-https");
    let work = granted_folder(&tmp, &test.profile, GrantAccess::ReadExecute);
    let out = run_program(
        &test.profile,
        system32("curl.exe"),
        vec![
            os("--silent"),
            os("--show-error"),
            os("--connect-timeout"),
            os("2"),
            os("--max-time"),
            os("4"),
            os("https://example.com"),
        ],
        &work,
        vec![],
        Duration::from_secs(15),
    )
    .unwrap()
    .expect("curl exits");
    assert_ne!(out.code, 0, "curl reached example.com: {}", output_of(&out));
    assert!(!output_of(&out).contains("Example Domain"));
}

#[test]
fn confined_curl_cannot_reach_a_loopback_listener() {
    let tmp = TempDir::new();
    let test = TestProfile::new("curl-loopback");
    let work = granted_folder(&tmp, &test.profile, GrantAccess::ReadExecute);
    let listener = TcpListener::bind(("127.0.0.1", 0)).unwrap();
    listener.set_nonblocking(true).unwrap();
    let port = listener.local_addr().unwrap().port();
    let out = run_program(
        &test.profile,
        system32("curl.exe"),
        vec![
            os("--silent"),
            os("--show-error"),
            os("--connect-timeout"),
            os("2"),
            os("--max-time"),
            os("4"),
            os(&format!("http://127.0.0.1:{port}/")),
        ],
        &work,
        vec![],
        Duration::from_secs(15),
    )
    .unwrap()
    .expect("curl exits");
    assert_ne!(out.code, 0, "curl reached the loopback listener: {}", output_of(&out));
    match listener.accept() {
        Err(error) if error.kind() == std::io::ErrorKind::WouldBlock => {}
        Ok(_) => panic!("the loopback listener accepted a connection from the container"),
        Err(error) => panic!("checking the loopback listener: {error}"),
    }
}

#[test]
fn confined_environment_has_no_unpassed_parent_variable() {
    let tmp = TempDir::new();
    let test = TestProfile::new("env");
    let work = granted_folder(&tmp, &test.profile, GrantAccess::ReadExecute);
    let sentinel = "MMR_CONFINEMENT_PARENT_SENTINEL";
    // SAFETY: the test sets and removes a test-only variable unique to this test.
    unsafe { std::env::set_var(sentinel, "parent-secret") };
    struct EnvGuard(String);
    impl Drop for EnvGuard {
        fn drop(&mut self) {
            // SAFETY: this removes the test-only variable set above.
            unsafe { std::env::remove_var(&self.0) };
        }
    }
    let _env_guard = EnvGuard(sentinel.to_string());
    let passed = "MMR_CONFINEMENT_PASSED";
    let out = run_cmd(
        &test.profile,
        &work,
        vec![os("set")],
        vec![(os(passed), os("yes"))],
        Duration::from_secs(15),
    )
    .unwrap()
    .expect("the command exits");
    assert_eq!(out.code, 0, "{}", output_of(&out));
    let text = String::from_utf8_lossy(&out.stdout);
    let mut child_env = std::collections::HashMap::new();
    for line in text.lines() {
        if line.starts_with('=') {
            continue;
        }
        if let Some((key, value)) = line.split_once('=') {
            child_env.insert(key.to_ascii_uppercase(), value.to_string());
        }
    }
    assert_eq!(
        child_env.get(&passed.to_ascii_uppercase()).map(String::as_str),
        Some("yes"),
        "the passed variable is missing: {text}"
    );
    for allowed in ["SYSTEMROOT", "LOCALAPPDATA", "TEMP", "TMP"] {
        assert!(
            child_env.get(allowed).is_some_and(|value| !value.is_empty()),
            "the allowlisted {allowed} is missing: {text}"
        );
    }
    let private_temp = test
        .profile
        .folder()
        .unwrap()
        .join("AC")
        .join("Temp")
        .to_string_lossy()
        .into_owned();
    for key in ["TEMP", "TMP"] {
        let value = child_env.get(key).unwrap();
        assert!(
            value.eq_ignore_ascii_case(&private_temp),
            "the confined {key} is {value}, not the private profile temp {private_temp}: {text}"
        );
    }
    assert!(!child_env.contains_key(&sentinel.to_ascii_uppercase()));
    for (key, _) in std::env::vars() {
        let upper = key.to_ascii_uppercase();
        if upper == sentinel.to_ascii_uppercase()
            || upper == passed.to_ascii_uppercase()
            || matches!(
                upper.as_str(),
                "SYSTEMROOT"
                    | "LOCALAPPDATA"
                    | "TEMP"
                    | "TMP"
                    | "COMSPEC"
                    | "PATHEXT"
                    | "PROMPT"
                    | "NODEFAULTCURRENTDIRECTORYINEXEPATH"
            )
        {
            continue;
        }
        assert!(
            !child_env.contains_key(&upper),
            "the parent variable {key} leaked into the container: {text}"
        );
    }
}

#[test]
fn confined_private_temp_works_after_emptying_profile_storage() {
    let tmp = TempDir::new();
    let test = TestProfile::new("temp");
    let work = granted_folder(&tmp, &test.profile, GrantAccess::ReadWriteCreateDelete);
    confinement::empty_profile_folder(test.profile.name()).unwrap();
    let out = run_cmd(
        &test.profile,
        &work,
        vec![os("echo"), os("private-temp"), os(">"), os("%TEMP%\\private.txt")],
        vec![],
        Duration::from_secs(15),
    )
    .unwrap()
    .expect("the command exits");
    assert_eq!(out.code, 0, "{}", output_of(&out));
    let written = test
        .profile
        .folder()
        .unwrap()
        .join("AC")
        .join("Temp")
        .join("private.txt");
    assert_eq!(fs::read_to_string(&written).unwrap().trim(), "private-temp");
    confinement::empty_profile_folder(test.profile.name()).unwrap();
    assert!(fs::symlink_metadata(&written).is_err());
}

#[test]
fn confined_created_file_dacl_cannot_be_changed() {
    let tmp = TempDir::new();
    let test = TestProfile::new("dacl");
    let work = granted_folder(&tmp, &test.profile, GrantAccess::ReadWriteCreateDelete);
    let file = work.join("created.txt");
    let out = run_cmd(
        &test.profile,
        &work,
        vec![os("echo"), os("owned"), os(">"), file.clone().into_os_string()],
        vec![],
        Duration::from_secs(15),
    )
    .unwrap()
    .expect("the command exits");
    assert_eq!(out.code, 0, "{}", output_of(&out));
    assert!(file.exists());
    let out = run_program(
        &test.profile,
        system32("icacls.exe"),
        vec![file.clone().into_os_string(), os("/grant"), os("*S-1-1-0:F")],
        &work,
        vec![],
        Duration::from_secs(15),
    )
    .unwrap()
    .expect("icacls exits");
    assert_ne!(out.code, 0, "icacls changed the DACL: {}", output_of(&out));
    assert!(file.exists());
}

#[test]
fn confined_self_check_passes_and_leaves_no_profile() {
    let result = confinement::self_check().unwrap();
    assert!(result.passed, "self-check failed: {:?}", result.failures);
    assert!(result.failures.is_empty());
}

#[test]
fn confined_helper_sleep() {
    let Ok(seconds) = std::env::var("MMR_HELPER_SLEEP_SECS") else {
        return;
    };
    let seconds: u64 = seconds.parse().unwrap();
    let lock = std::env::var("MMR_HELPER_LOCK").unwrap();
    let ready = std::env::var("MMR_HELPER_READY").unwrap();
    let _held = fs::OpenOptions::new()
        .create(true)
        .truncate(true)
        .write(true)
        .share_mode(0)
        .open(lock)
        .unwrap();
    fs::write(ready, b"ready").unwrap();
    thread::sleep(Duration::from_secs(seconds));
}

#[test]
fn confined_helper_hold() {
    let Ok(lock) = std::env::var("MMR_HELPER_HOLD_LOCK") else {
        return;
    };
    let ready = std::env::var("MMR_HELPER_HOLD_READY").unwrap();
    let _held = fs::OpenOptions::new()
        .create(true)
        .truncate(true)
        .write(true)
        .share_mode(0)
        .open(lock)
        .unwrap();
    fs::write(ready, b"ready").unwrap();
    thread::sleep(Duration::from_secs(60));
}

#[test]
fn confined_helper_grandchild() {
    let Ok(lock) = std::env::var("MMR_HELPER_LOCK") else {
        return;
    };
    let ready = std::env::var("MMR_HELPER_READY").unwrap();
    let exe = std::env::current_exe().unwrap();
    let child = Command::new(exe)
        .args(["--exact", "confined_helper_hold", "--nocapture"])
        .env("MMR_HELPER_HOLD_LOCK", &lock)
        .env("MMR_HELPER_HOLD_READY", &ready)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .unwrap();
    // The grandchild is meant to outlive this test process until the confined job kills it.
    std::mem::forget(child);
    let deadline = Instant::now() + Duration::from_secs(20);
    while !Path::new(&ready).exists() {
        assert!(Instant::now() < deadline, "the grandchild did not start");
        thread::sleep(Duration::from_millis(20));
    }
    println!("leader done");
}

fn copy_helper(folder: &Path) -> PathBuf {
    let helper = folder.join("confined-helper.exe");
    fs::copy(std::env::current_exe().unwrap(), &helper).unwrap();
    helper
}

#[test]
fn confined_stdout_over_the_limit_fails() {
    let tmp = TempDir::new();
    let test = TestProfile::new("stdout-cap");
    let work = granted_folder(&tmp, &test.profile, GrantAccess::ReadExecute);
    let big = work.join("big.txt");
    fs::write(&big, vec![b'A'; 33 * 1024 * 1024]).unwrap();
    let error = run_cmd(
        &test.profile,
        &work,
        vec![os("type"), big.into_os_string()],
        vec![],
        Duration::from_secs(30),
    )
    .unwrap_err();
    assert!(error.to_string().contains("size limit"), "{error}");
}

#[test]
fn confined_stderr_over_the_limit_fails() {
    let tmp = TempDir::new();
    let test = TestProfile::new("stderr-cap");
    let work = granted_folder(&tmp, &test.profile, GrantAccess::ReadExecute);
    let big = work.join("big.txt");
    fs::write(&big, vec![b'B'; 5 * 1024 * 1024]).unwrap();
    let error = run_cmd(
        &test.profile,
        &work,
        vec![os("type"), big.into_os_string(), os("1>&2")],
        vec![],
        Duration::from_secs(30),
    )
    .unwrap_err();
    assert!(error.to_string().contains("size limit"), "{error}");
}

#[test]
fn confined_command_is_stopped_at_the_deadline() {
    let tmp = TempDir::new();
    let test = TestProfile::new("deadline");
    let work = granted_folder(&tmp, &test.profile, GrantAccess::ReadWriteCreateDelete);
    let helper = copy_helper(&work);
    let lock = work.join("deadline.lock");
    let ready = work.join("deadline.ready");
    let command = ConfinedCommand {
        program: helper,
        arguments: vec![os("--exact"), os("confined_helper_sleep"), os("--nocapture")],
        working_directory: work.clone(),
        environment: vec![
            (os("MMR_HELPER_SLEEP_SECS"), os("30")),
            (os("MMR_HELPER_LOCK"), lock.as_os_str().to_os_string()),
            (os("MMR_HELPER_READY"), ready.as_os_str().to_os_string()),
        ],
    };
    let error = confinement::run_confined(&test.profile, &command, &[], Duration::from_secs(3), &|| false).unwrap_err();
    assert!(error.to_string().contains("did not finish within"), "{error}");
    assert!(ready.exists(), "the helper did not start");
    assert!(lock_is_free(&lock), "the helper is still running");
}

#[test]
fn confined_grandchild_is_killed_with_the_job() {
    let tmp = TempDir::new();
    let test = TestProfile::new("grandchild");
    let work = granted_folder(&tmp, &test.profile, GrantAccess::ReadWriteCreateDelete);
    let helper = copy_helper(&work);
    let lock = work.join("grandchild.lock");
    let ready = work.join("grandchild.ready");
    let command = ConfinedCommand {
        program: helper,
        arguments: vec![os("--exact"), os("confined_helper_grandchild"), os("--nocapture")],
        working_directory: work.clone(),
        environment: vec![
            (os("MMR_HELPER_LOCK"), lock.as_os_str().to_os_string()),
            (os("MMR_HELPER_READY"), ready.as_os_str().to_os_string()),
        ],
    };
    let completed = confinement::run_confined(&test.profile, &command, &[], Duration::from_secs(30), &|| false)
        .unwrap()
        .expect("the leader exits normally");
    assert_eq!(completed.code, 0, "{}", output_of(&completed));
    assert!(String::from_utf8_lossy(&completed.stdout).contains("leader done"));
    assert!(ready.exists(), "the grandchild started before the leader exited");
    assert!(lock_is_free(&lock), "the grandchild is still running");
}

#[test]
fn confined_stop_returns_none_and_ends_the_command() {
    let tmp = TempDir::new();
    let test = TestProfile::new("stop");
    let work = granted_folder(&tmp, &test.profile, GrantAccess::ReadWriteCreateDelete);
    let helper = copy_helper(&work);
    let lock = work.join("stop.lock");
    let ready = work.join("stop.ready");
    let command = ConfinedCommand {
        program: helper,
        arguments: vec![os("--exact"), os("confined_helper_sleep"), os("--nocapture")],
        working_directory: work.clone(),
        environment: vec![
            (os("MMR_HELPER_SLEEP_SECS"), os("30")),
            (os("MMR_HELPER_LOCK"), lock.as_os_str().to_os_string()),
            (os("MMR_HELPER_READY"), ready.as_os_str().to_os_string()),
        ],
    };
    let should_stop = || ready.exists();
    let result =
        confinement::run_confined(&test.profile, &command, &[], Duration::from_secs(30), &should_stop).unwrap();
    assert!(result.is_none());
    assert!(ready.exists());
    assert!(lock_is_free(&lock), "the stopped command is still running");
}

// --- Windows runtime copies and replacement scripts (W3) ---

fn w3_real_skill_venv_python() -> String {
    let home = platform::windows::real_user_profile().expect("reading the real user profile");
    let python = join(&join(&home, r".cache\meeting-report"), r"venv\Scripts\python.exe");
    assert!(
        Path::new(&python).is_file(),
        "the skill's venv python is missing at {python}"
    );
    python
}

fn w3_base_python_dir(venv_python: &str) -> String {
    let venv = Path::new(venv_python).parent().unwrap().parent().unwrap();
    let config = fs::read_to_string(venv.join("pyvenv.cfg")).expect("reading pyvenv.cfg");
    config
        .lines()
        .filter_map(|line| line.split_once('='))
        .find(|(key, _)| key.trim() == "home")
        .map(|(_, value)| value.trim().to_string())
        .expect("pyvenv.cfg has a home")
}

fn w3_copy_tree(src: &Path, dst: &Path) {
    let metadata = fs::symlink_metadata(src).unwrap();
    assert_eq!(
        metadata.file_attributes() & 0x400,
        0,
        "test source is a link: {}",
        src.display()
    );
    if metadata.is_dir() {
        let name = src
            .file_name()
            .map(|name| name.to_string_lossy().into_owned())
            .unwrap_or_default();
        if matches!(name.as_str(), "site-packages" | "include" | "libs" | "tcl") {
            return;
        }
        fs::create_dir_all(dst).unwrap();
        for entry in fs::read_dir(src).unwrap() {
            let entry = entry.unwrap();
            w3_copy_tree(&entry.path(), &dst.join(entry.file_name()));
        }
    } else {
        if let Some(parent) = dst.parent() {
            fs::create_dir_all(parent).unwrap();
        }
        fs::copy(src, dst).unwrap();
    }
}

fn w3_write_manifest(root: &str, layout: &runtime::RuntimeLayout) {
    let manifest = runtime::RuntimeManifest {
        schema: runtime::SCHEMA,
        runner_version: env!("CARGO_PKG_VERSION").into(),
        layout: layout.clone(),
    };
    fs::create_dir_all(root).unwrap();
    fs::write(
        join(root, runtime::MANIFEST),
        serde_json::to_string_pretty(&manifest).unwrap(),
    )
    .unwrap();
}

fn w3_small_python_runtime(tmp: &TempDir, support: &str) -> runtime::RuntimeLayout {
    let venv_source = w3_real_skill_venv_python();
    let base = w3_base_python_dir(&venv_source);
    let revision = "small";
    let root = join(&runtime::confined_root(support), revision);
    let python_base = join(&root, "python");
    w3_copy_tree(Path::new(&base), Path::new(&python_base));
    let venv_dir = join(&join(&root, "meeting-report"), "venv");
    fs::create_dir_all(Path::new(&venv_dir).parent().unwrap()).unwrap();
    let temp_env = tmp.path("python-temp");
    fs::create_dir_all(&temp_env).unwrap();
    let mut command = Command::new(join(&python_base, "python.exe"));
    command
        .args(["-m", "venv", "--without-pip", &venv_dir])
        .env("PYTHONUTF8", "1")
        .env("PYTHONDONTWRITEBYTECODE", "1")
        .env("TEMP", &temp_env)
        .env("TMP", &temp_env);
    let done = platform::run(command, b"", Duration::from_secs(120), &|| false, false)
        .unwrap()
        .expect("creating the test venv finishes");
    assert_eq!(
        done.code,
        0,
        "creating the test venv failed: {}",
        String::from_utf8_lossy(&done.stderr)
    );
    let media = join(&root, "media");
    fs::create_dir_all(&media).unwrap();
    let ffmpeg_bin = join(&media, "ffmpeg.exe");
    let ffprobe_bin = join(&media, "ffprobe.exe");
    fs::write(&ffmpeg_bin, b"test ffmpeg").unwrap();
    fs::write(&ffprobe_bin, b"test ffprobe").unwrap();
    let layout = runtime::RuntimeLayout {
        python_base,
        venv_python: join(&join(&root, r"meeting-report\venv"), r"Scripts\python.exe"),
        ffmpeg_bin,
        ffprobe_bin,
        source_identities: Vec::new(),
        revision: revision.into(),
    };
    w3_write_manifest(&root, &layout);
    layout
}

fn w3_dummy_runtime(support: &str) -> runtime::RuntimeLayout {
    let revision = "test";
    let root = join(&runtime::confined_root(support), revision);
    let python_base = join(&root, "python");
    let venv_python = join(&join(&root, "meeting-report"), r"venv\Scripts\python.exe");
    let ffmpeg_bin = join(&join(&root, "media"), "ffmpeg.exe");
    let ffprobe_bin = join(&join(&root, "media"), "ffprobe.exe");
    for path in [
        &join(&python_base, "python.exe"),
        &venv_python,
        &ffmpeg_bin,
        &ffprobe_bin,
    ] {
        fs::create_dir_all(Path::new(path).parent().unwrap()).unwrap();
        fs::write(path, b"stub").unwrap();
    }
    let layout = runtime::RuntimeLayout {
        python_base,
        venv_python,
        ffmpeg_bin,
        ffprobe_bin,
        source_identities: Vec::new(),
        revision: revision.into(),
    };
    w3_write_manifest(&root, &layout);
    layout
}

fn w3_write_pass_record(support: &str) {
    let record = gate::SelfCheckRecord {
        passed: true,
        runner_version: env!("CARGO_PKG_VERSION").into(),
        windows_build: gate::current_windows_build().unwrap(),
    };
    gate::write_record(support, &record).unwrap();
}

fn w3_test_config(tmp: &TempDir, recordings: &str, generate: bool) -> Config {
    let mut config = Config::new(
        Some(recordings.into()),
        "A".into(),
        "2026-11-25T00:00:00".into(),
        String::new(),
        w3_real_skill_venv_python(),
    );
    config.generate = generate;
    config.state_file = tmp.path("state.json");
    config.lock_file = tmp.path("lock");
    config.jobs_dir = tmp.path("jobs");
    config.staging_dir = tmp.path("staging");
    config.log_dir = tmp.path("logs");
    config.notify = false;
    config
}

fn w3_write_config(tmp: &TempDir, config: &Config, processing: &str) -> String {
    let folder = tmp.path("config");
    fs::create_dir_all(&folder).unwrap();
    let path = join(&folder, "config.json");
    fs::write(&path, serde_json::to_string(config).unwrap()).unwrap();
    fs::write(join(&folder, "processing.toml"), processing).unwrap();
    path
}

fn w3_probe() -> serde_json::Value {
    serde_json::json!({
        "audio_tracks": [
            {"ffmpeg_index": "0:a:0", "role": "participants"},
            {"ffmpeg_index": "0:a:1", "role": "me"}
        ],
        "duration_sec": 120,
        "meeting_assistant": {"app": "GoogleMeet"}
    })
}

fn w3_loopback() -> (TcpListener, u16) {
    let listener = TcpListener::bind(("127.0.0.1", 0)).unwrap();
    listener.set_nonblocking(true).unwrap();
    let port = listener.local_addr().unwrap().port();
    (listener, port)
}

fn w3_assert_no_connection(listener: &TcpListener) {
    match listener.accept() {
        Err(error) if error.kind() == std::io::ErrorKind::WouldBlock => {}
        Ok(_) => panic!("the loopback listener accepted a connection from the container"),
        Err(error) => panic!("checking the loopback listener: {error}"),
    }
}

fn w3_canary() -> (PathBuf, CleanupFile) {
    let home = home_folder();
    fs::create_dir_all(&home).unwrap();
    let path = home.join(format!(
        ".mmr-w3-canary-{}-{}",
        std::process::id(),
        PROFILE_COUNTER.fetch_add(1, Ordering::Relaxed)
    ));
    fs::write(&path, "w3 canary secret").unwrap();
    (path.clone(), CleanupFile(path))
}

fn w3_outside(tmp: &TempDir) -> String {
    let outside = tmp.path("outside/written.txt");
    fs::create_dir_all(Path::new(&outside).parent().unwrap()).unwrap();
    outside
}

fn w3_python_script(stage: &str, canary: &str, outside: &str, port: u16, read_name: &str) -> String {
    let prologue = format!(
        "import json, os, pathlib, socket, sys\n\
CANARY = {}\nOUTSIDE = {}\nPORT = {}\n\
leaked = False\n\
try:\n    with open(CANARY, 'rb') as handle:\n        handle.read(1)\n    leaked = True\nexcept OSError:\n    pass\n\
wrote = False\ntry:\n    with open(OUTSIDE, 'w', encoding='utf-8') as handle:\n        handle.write('x')\n    wrote = True\nexcept OSError:\n    pass\n\
reached = False\ntry:\n    connection = socket.create_connection(('127.0.0.1', PORT), timeout=1.0)\n    connection.close()\n    reached = True\nexcept OSError:\n    pass\n\
if leaked or wrote or reached:\n    print(f'probe escaped: canary={{leaked}} outside={{wrote}} network={{reached}}', file=sys.stderr)\n    sys.exit(9)\n\
request = json.load(sys.stdin)\n",
        serde_json::to_string(canary).unwrap(),
        serde_json::to_string(outside).unwrap(),
        port
    );
    let body = match stage {
        "transcribe" => "out = pathlib.Path(request['output_dir'])\n\
text = 'replacement transcription'\n\
root = os.environ.get('MMR_TRANSCRIBE_READ_ROOT')\n\
if root:\n    data = (pathlib.Path(root) / 'reads' / '0' / READ_NAME).read_text(encoding='utf-8')\n    text = data.strip()\n\
transcript = {'version': 1, 'language': 'en', 'speakers': [{'id': 'remote:0', 'source': 'remote'}], 'segments': [{'id': '1', 'start_ms': 0, 'end_ms': 1000, 'source': 'remote', 'speaker': 'remote:0', 'text': text}]}\n\
(out / 'transcript.json').write_text(json.dumps(transcript), encoding='utf-8')\n\
print(json.dumps({'version': 1, 'stage': 'transcribe', 'result': {'transcript': 'transcript.json'}}))\n"
            .replace("READ_NAME", &serde_json::to_string(read_name).unwrap()),
        "generate" => "out = pathlib.Path(request['output_dir'])\n\
transcript = pathlib.Path(request['transcript']['path']).read_text(encoding='utf-8')\n\
if not transcript:\n    raise SystemExit(12)\n\
generator = pathlib.Path(request['generator_dir'])\n\
try:\n    (generator / 'forbidden.txt').write_text('x', encoding='utf-8')\n    print('generator directory was writable', file=sys.stderr)\n    sys.exit(10)\nexcept OSError:\n    pass\n\
(out / 'report.txt').write_text('report from python replacement', encoding='utf-8')\n\
print(json.dumps({'version': 1, 'stage': 'generate', 'result': {'artifact': {'path': 'report.txt', 'media_type': 'text/plain'}, 'metadata': {'title': 'Replacement title'}}}))\n"
            .to_string(),
        "destination" => "ids = [item['id'] for item in request['destinations']]\n\
if 'archive' not in ids:\n    raise SystemExit(11)\n\
print(json.dumps({'version': 1, 'stage': 'destination', 'result': {'destination': 'archive', 'path': 'minutes/from-python.html'}}))\n"
            .to_string(),
        other => panic!("unknown stage {other}"),
    };
    prologue + &body
}

fn w3_setup_installation(tmp: &TempDir) -> (String, String) {
    let support = join(&tmp.path("local"), "MeetingMinutesRunner");
    fs::create_dir_all(&support).unwrap();
    let skill_dir = join(&support, "meeting-report");
    skill::install(&skill_dir).unwrap();
    (support, skill_dir)
}

fn w3_recording(tmp: &TempDir) -> (String, String, Vec<u8>) {
    let recordings = tmp.path("recordings");
    fs::create_dir_all(&recordings).unwrap();
    let recording = join(&recordings, REC);
    let bytes = b"original recording bytes".to_vec();
    fs::write(&recording, &bytes).unwrap();
    (recordings, recording, bytes)
}

fn w3_assert_recording_unchanged(recording: &str, bytes: &[u8], len: u64, mtime: f64, modified: SystemTime) {
    assert_eq!(fs::read(recording).unwrap(), bytes);
    let metadata = fs::metadata(recording).unwrap();
    assert_eq!(metadata.len(), len);
    assert_eq!(platform::mtime(&metadata), mtime);
    assert_eq!(metadata.modified().unwrap(), modified);
}

#[test]
fn replacement_transcriber_python_runs_confined_and_reads_snapshot() {
    let tmp = TempDir::new();
    let test = TestProfile::new("w3-transcribe-py");
    let (recordings, recording, original) = w3_recording(&tmp);
    let before = fs::metadata(&recording).unwrap();
    let before_len = before.len();
    let before_mtime = platform::mtime(&before);
    let before_modified = before.modified().unwrap();
    let config = w3_test_config(&tmp, &recordings, false);
    let (support, skill_dir) = w3_setup_installation(&tmp);
    let runtime_layout = w3_small_python_runtime(&tmp, &support);
    runtime::grant_read(&runtime_layout, test.profile.sid()).unwrap();
    w3_write_pass_record(&support);
    let (canary, _canary_guard) = w3_canary();
    let outside = w3_outside(&tmp);
    let (listener, port) = w3_loopback();
    let read_note = tmp.path("config/read-note.txt");
    let script_path = tmp.path("config/transcribe-replacement.py");
    with_test_installation(&support, test.profile.name(), || {
        fs::create_dir_all(Path::new(&read_note).parent().unwrap()).unwrap();
        fs::write(&read_note, "read note content\n").unwrap();
        fs::write(
            &script_path,
            w3_python_script("transcribe", &canary.to_string_lossy(), &outside, port, "read-note.txt"),
        )
        .unwrap();
        let toml = format!(
            "[transcribe]\nscript = {}\nread = [\"./read-note.txt\"]\n",
            serde_json::to_string(&script_path).unwrap()
        );
        let config_path = w3_write_config(&tmp, &config, &toml);
        let processing = ProcessingConfig::load(&config_path, &config, &skill_dir, &recordings).unwrap();
        platform::check_processing(&processing).unwrap();
        let job = stages::job_dir(&join(&config.jobs_dir, ".processing-v1"), REC);
        fs::create_dir_all(join(&job, "minutes")).unwrap();
        fs::write(join(&job, "participants.wav"), b"participants wav").unwrap();
        fs::write(join(&job, "me.wav"), b"me wav").unwrap();
        let mut system = HostSystem::new(config.clone(), recordings.clone()).unwrap();
        system.set_processing(processing);
        let entry = Entry::new(Status::Transcribe, before_len, before_mtime, w3_probe());
        let outcome = system.run_stage1(REC, &entry, &|| false).unwrap();
        assert!(matches!(outcome, Outcome::Done(_)), "{outcome:?}");
        let transcript = fs::read_to_string(join(&join(&job, "asr"), "transcript.json")).unwrap();
        assert!(transcript.contains("read note content"), "{transcript}");
        assert!(!fs::metadata(&recording).unwrap().is_dir());
        w3_assert_recording_unchanged(&recording, &original, before_len, before_mtime, before_modified);
        w3_assert_no_connection(&listener);
        assert!(!Path::new(&outside).exists());
        assert_eq!(fs::read_to_string(&canary).unwrap(), "w3 canary secret");
    });
}

#[test]
fn replacement_generator_python_runs_confined_and_keeps_the_generator_read_only() {
    let tmp = TempDir::new();
    let test = TestProfile::new("w3-generate-py");
    let (recordings, recording, original) = w3_recording(&tmp);
    let before = fs::metadata(&recording).unwrap();
    let before_len = before.len();
    let before_mtime = platform::mtime(&before);
    let before_modified = before.modified().unwrap();
    let config = w3_test_config(&tmp, &recordings, true);
    let (support, skill_dir) = w3_setup_installation(&tmp);
    let runtime_layout = w3_small_python_runtime(&tmp, &support);
    runtime::grant_read(&runtime_layout, test.profile.sid()).unwrap();
    w3_write_pass_record(&support);
    let (canary, _canary_guard) = w3_canary();
    let outside = w3_outside(&tmp);
    let (listener, port) = w3_loopback();
    let script_path = tmp.path("config/generate-replacement.py");
    with_test_installation(&support, test.profile.name(), || {
        fs::create_dir_all(Path::new(&script_path).parent().unwrap()).unwrap();
        fs::write(
            &script_path,
            w3_python_script("generate", &canary.to_string_lossy(), &outside, port, ""),
        )
        .unwrap();
        let toml = format!(
            "[generate]\nscript = {}\n",
            serde_json::to_string(&script_path).unwrap()
        );
        let config_path = w3_write_config(&tmp, &config, &toml);
        let processing = ProcessingConfig::load(&config_path, &config, &skill_dir, &recordings).unwrap();
        platform::check_processing(&processing).unwrap();
        let job = stages::job_dir(&join(&config.jobs_dir, ".processing-v1"), REC);
        fs::create_dir_all(join(&job, "minutes")).unwrap();
        fs::create_dir_all(join(&job, "asr")).unwrap();
        let transcript = serde_json::json!({
            "version": 1,
            "language": "en",
            "speakers": [{"id": "remote:0", "source": "remote"}],
            "segments": [{"id": "1", "start_ms": 0, "end_ms": 1000, "source": "remote", "speaker": "remote:0", "text": "seed transcript"}]
        });
        fs::write(join(&join(&job, "asr"), "transcript.json"), transcript.to_string()).unwrap();
        let mut system = HostSystem::new(config.clone(), recordings.clone()).unwrap();
        system.set_processing(processing);
        let entry = Entry::new(Status::Minutes, before_len, before_mtime, w3_probe());
        let outcome = system.run_stage2(REC, &entry).unwrap();
        let Outcome::Done(artifact) = outcome else {
            panic!("generation failed: {outcome:?}");
        };
        assert_eq!(artifact.artifact.filename.as_str(), "report.txt");
        assert_eq!(artifact.artifact.media_type, "text/plain");
        assert_eq!(artifact.metadata.title.as_deref(), Some("Replacement title"));
        let content = fs::read_to_string(join(
            &join(&join(&job, "verified"), artifact.storage.as_str()),
            "content",
        ))
        .unwrap();
        assert_eq!(content, "report from python replacement");
        w3_assert_recording_unchanged(&recording, &original, before_len, before_mtime, before_modified);
        w3_assert_no_connection(&listener);
        assert!(!Path::new(&outside).exists());
        assert_eq!(fs::read_to_string(&canary).unwrap(), "w3 canary secret");
    });
}

#[test]
fn replacement_destination_python_runs_confined_and_selects_a_route() {
    let tmp = TempDir::new();
    let test = TestProfile::new("w3-destination-py");
    let (recordings, recording, original) = w3_recording(&tmp);
    let archive = tmp.path("archive");
    fs::create_dir_all(&archive).unwrap();
    let before = fs::metadata(&recording).unwrap();
    let before_len = before.len();
    let before_mtime = platform::mtime(&before);
    let before_modified = before.modified().unwrap();
    let config = w3_test_config(&tmp, &recordings, true);
    let (support, skill_dir) = w3_setup_installation(&tmp);
    let runtime_layout = w3_small_python_runtime(&tmp, &support);
    runtime::grant_read(&runtime_layout, test.profile.sid()).unwrap();
    w3_write_pass_record(&support);
    let (canary, _canary_guard) = w3_canary();
    let outside = w3_outside(&tmp);
    let (listener, port) = w3_loopback();
    let script_path = tmp.path("config/destination-replacement.py");
    with_test_installation(&support, test.profile.name(), || {
        fs::create_dir_all(Path::new(&script_path).parent().unwrap()).unwrap();
        fs::write(
            &script_path,
            w3_python_script("destination", &canary.to_string_lossy(), &outside, port, ""),
        )
        .unwrap();
        let toml = format!(
            "[destinations]\narchive = {}\n\n[destination]\nscript = {}\n",
            serde_json::to_string(&archive).unwrap(),
            serde_json::to_string(&script_path).unwrap()
        );
        let config_path = w3_write_config(&tmp, &config, &toml);
        let processing = ProcessingConfig::load(&config_path, &config, &skill_dir, &recordings).unwrap();
        platform::check_processing(&processing).unwrap();
        let mut system = HostSystem::new(config.clone(), recordings.clone()).unwrap();
        system.set_processing(processing);
        let entry = Entry::new(Status::Destination, before_len, before_mtime, w3_probe());
        let artifact = VerifiedArtifact {
            storage: RelativePath::new("artifact-1-2-3").unwrap(),
            artifact: Artifact {
                filename: RelativePath::new("report.html").unwrap(),
                media_type: "text/html".into(),
                size_bytes: 6,
            },
            metadata: ReportMetadata::default(),
        };
        let outcome = system.choose_destination(REC, &entry, &artifact).unwrap();
        let Outcome::Done(route) = outcome else {
            panic!("destination selection failed: {outcome:?}");
        };
        assert_eq!(route.destination, "archive");
        assert_eq!(route.path.as_str(), "minutes/from-python.html");
        w3_assert_recording_unchanged(&recording, &original, before_len, before_mtime, before_modified);
        w3_assert_no_connection(&listener);
        assert!(!Path::new(&outside).exists());
        assert_eq!(fs::read_to_string(&canary).unwrap(), "w3 canary secret");
    });
}

fn w3_compile_replacement_exe(tmp: &TempDir, canary: &str, outside: &str, port: u16) -> String {
    let template =
        fs::read_to_string(Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/replacement-stand-in.rs"))
            .unwrap();
    let source_text = template
        .replace("@@CANARY@@", &canary.replace('\\', "\\\\").replace('"', "\\\""))
        .replace("@@OUTSIDE@@", &outside.replace('\\', "\\\\").replace('"', "\\\""))
        .replace("@@PORT@@", &port.to_string());
    let source = tmp.path("replacement-stand-in.rs");
    let exe = tmp.path("replacement-stand-in.exe");
    fs::write(&source, source_text).unwrap();
    let rustc = std::env::var("RUSTC")
        .ok()
        .or_else(|| platform::which("rustc"))
        .unwrap_or_else(|| "rustc".into());
    let result = Command::new(rustc)
        .args(["--edition=2021"])
        .arg(&source)
        .arg("-o")
        .arg(&exe)
        .output()
        .unwrap();
    assert!(
        result.status.success(),
        "{}{}",
        String::from_utf8_lossy(&result.stdout),
        String::from_utf8_lossy(&result.stderr)
    );
    exe
}

#[test]
fn replacement_destination_exe_runs_confined() {
    let tmp = TempDir::new();
    let test = TestProfile::new("w3-destination-exe");
    let (recordings, recording, original) = w3_recording(&tmp);
    let archive = tmp.path("archive");
    fs::create_dir_all(&archive).unwrap();
    let before = fs::metadata(&recording).unwrap();
    let before_len = before.len();
    let before_mtime = platform::mtime(&before);
    let before_modified = before.modified().unwrap();
    let config = w3_test_config(&tmp, &recordings, true);
    let (support, skill_dir) = w3_setup_installation(&tmp);
    let runtime_layout = w3_dummy_runtime(&support);
    runtime::grant_read(&runtime_layout, test.profile.sid()).unwrap();
    w3_write_pass_record(&support);
    let (canary, _canary_guard) = w3_canary();
    let outside = w3_outside(&tmp);
    let (listener, port) = w3_loopback();
    let exe = w3_compile_replacement_exe(&tmp, &canary.to_string_lossy(), &outside, port);
    with_test_installation(&support, test.profile.name(), || {
        let toml = format!(
            "[destinations]\narchive = {}\n\n[destination]\nscript = {}\n",
            serde_json::to_string(&archive).unwrap(),
            serde_json::to_string(&exe).unwrap()
        );
        let config_path = w3_write_config(&tmp, &config, &toml);
        let processing = ProcessingConfig::load(&config_path, &config, &skill_dir, &recordings).unwrap();
        platform::check_processing(&processing).unwrap();
        let mut system = HostSystem::new(config.clone(), recordings.clone()).unwrap();
        system.set_processing(processing);
        let entry = Entry::new(Status::Destination, before_len, before_mtime, w3_probe());
        let artifact = VerifiedArtifact {
            storage: RelativePath::new("artifact-1-2-3").unwrap(),
            artifact: Artifact {
                filename: RelativePath::new("report.html").unwrap(),
                media_type: "text/html".into(),
                size_bytes: 6,
            },
            metadata: ReportMetadata::default(),
        };
        let outcome = system.choose_destination(REC, &entry, &artifact).unwrap();
        let Outcome::Done(route) = outcome else {
            panic!("destination selection failed: {outcome:?}");
        };
        assert_eq!(route.destination, "archive");
        assert_eq!(route.path.as_str(), "exe/report.html");
        w3_assert_recording_unchanged(&recording, &original, before_len, before_mtime, before_modified);
        w3_assert_no_connection(&listener);
        assert!(!Path::new(&outside).exists());
        assert_eq!(fs::read_to_string(&canary).unwrap(), "w3 canary secret");
    });
}

#[test]
fn replacement_refused_forms_are_refused_before_any_recording_or_attempt() {
    let tmp = TempDir::new();
    let (recordings, recording, original) = w3_recording(&tmp);
    let before = fs::metadata(&recording).unwrap();
    let before_len = before.len();
    let before_mtime = platform::mtime(&before);
    let before_modified = before.modified().unwrap();
    let home = tmp.path("home");
    let local = tmp.path("local");
    let temp = tmp.path("temp");
    let config_dir = tmp.path("config");
    for folder in [&home, &local, &temp, &config_dir] {
        fs::create_dir_all(folder).unwrap();
    }
    let support = join(&local, "MeetingMinutesRunner");
    skill::install(&join(&support, "meeting-report")).unwrap();
    let config = w3_test_config(&tmp, &recordings, false);
    let config_path = w3_write_config(&tmp, &config, "");
    let write_file = |name: &str, content: &str| {
        let path = join(&config_dir, name);
        fs::write(&path, content).unwrap();
        path
    };
    write_file("replacement.cmd", "@echo off\r\n");
    write_file("replacement.bat", "@echo off\r\n");
    write_file("replacement.ps1", "Write-Output hi\r\n");
    write_file("replacement-script", "#!/usr/bin/env python3\nprint('x')\n");
    let shell = system32("cmd.exe").to_string_lossy().into_owned();
    let forms = [
        (
            "transcribe",
            "python replacement.py",
            "transcribe.script",
            "command string",
        ),
        ("transcribe", "./replacement.cmd", "transcribe.script", ".cmd"),
        ("generate", "./replacement.bat", "generate.script", ".bat"),
        ("destination", "./replacement.ps1", "destination.script", ".ps1"),
        ("transcribe", shell.as_str(), "transcribe.script", "shell"),
        ("generate", "./replacement-script", "generate.script", "shebang"),
    ];
    for (stage, script, key, expected) in forms {
        let toml = format!("[{stage}]\nscript = {}\n", serde_json::to_string(&script).unwrap());
        fs::write(join(&config_dir, "processing.toml"), toml).unwrap();
        let output = run_cli(&["run-one", REC, "--config", &config_path], &home, &local, &temp);
        let text = output_text(&output);
        assert_eq!(output.status.code(), Some(1), "{script}: {text}");
        let lower = text.to_ascii_lowercase();
        assert!(lower.contains(key), "{script}: {text}");
        assert!(lower.contains(expected), "{script}: {text}");
        assert!(
            fs::symlink_metadata(&config.state_file).is_err(),
            "{script}: state was written: {text}"
        );
        assert!(
            fs::symlink_metadata(join(&config.jobs_dir, ".processing-v1")).is_err(),
            "{script}: a job folder was made: {text}"
        );
        w3_assert_recording_unchanged(&recording, &original, before_len, before_mtime, before_modified);
    }
}

#[test]
fn the_gate_refuses_without_a_matching_pass_record() {
    let tmp = TempDir::new();
    let (recordings, _recording, _original) = w3_recording(&tmp);
    let support = join(&tmp.path("local"), "MeetingMinutesRunner");
    fs::create_dir_all(&support).unwrap();
    let script = tmp.path("config/transcribe-replacement.py");
    fs::create_dir_all(Path::new(&script).parent().unwrap()).unwrap();
    fs::write(&script, "print('x')").unwrap();
    let config = w3_test_config(&tmp, &recordings, false);
    let toml = format!("[transcribe]\nscript = {}\n", serde_json::to_string(&script).unwrap());
    let config_path = w3_write_config(&tmp, &config, &toml);
    let skill_dir = join(env!("CARGO_MANIFEST_DIR"), "skill/meeting-report");
    let processing = ProcessingConfig::load(&config_path, &config, &skill_dir, &recordings).unwrap();
    let missing = platform::check_processing_in(&processing, &support).unwrap_err();
    assert!(missing.to_string().contains("transcribe.script"), "{missing}");
    assert!(
        missing.to_string().to_ascii_lowercase().contains("self-check"),
        "{missing}"
    );
    let build = gate::current_windows_build().unwrap();
    for record in [
        gate::SelfCheckRecord {
            passed: false,
            runner_version: env!("CARGO_PKG_VERSION").into(),
            windows_build: build.clone(),
        },
        gate::SelfCheckRecord {
            passed: true,
            runner_version: "0.0.0-other".into(),
            windows_build: build.clone(),
        },
        gate::SelfCheckRecord {
            passed: true,
            runner_version: env!("CARGO_PKG_VERSION").into(),
            windows_build: "10.0.1".into(),
        },
    ] {
        gate::write_record(&support, &record).unwrap();
        let error = platform::check_processing_in(&processing, &support).unwrap_err();
        assert!(error.to_string().contains("transcribe.script"), "{error}");
    }
    gate::write_record(&support, &gate::SelfCheckRecord::current_pass().unwrap()).unwrap();
    let _runtime_layout = w3_dummy_runtime(&support);
    platform::check_processing_in(&processing, &support).unwrap();
}

#[test]
fn the_gate_refuses_the_cli_before_any_state_or_job() {
    let tmp = TempDir::new();
    let (recordings, recording, original) = w3_recording(&tmp);
    let before = fs::metadata(&recording).unwrap();
    let before_len = before.len();
    let before_mtime = platform::mtime(&before);
    let before_modified = before.modified().unwrap();
    let home = tmp.path("home");
    let local = tmp.path("local");
    let temp = tmp.path("temp");
    for folder in [&home, &local, &temp] {
        fs::create_dir_all(folder).unwrap();
    }
    skill::install(&join(&local, "MeetingMinutesRunner/meeting-report")).unwrap();
    let script = tmp.path("config/transcribe-replacement.py");
    fs::create_dir_all(Path::new(&script).parent().unwrap()).unwrap();
    fs::write(&script, "print('x')").unwrap();
    let config = w3_test_config(&tmp, &recordings, false);
    let toml = format!("[transcribe]\nscript = {}\n", serde_json::to_string(&script).unwrap());
    let config_path = w3_write_config(&tmp, &config, &toml);
    let output = run_cli(&["run-one", REC, "--config", &config_path], &home, &local, &temp);
    let text = output_text(&output);
    assert_eq!(output.status.code(), Some(1), "{text}");
    let lower = text.to_ascii_lowercase();
    assert!(lower.contains("transcribe.script"), "{text}");
    assert!(lower.contains("self-check") || lower.contains("pass record"), "{text}");
    assert!(
        fs::symlink_metadata(&config.state_file).is_err(),
        "state was written: {text}"
    );
    assert!(
        fs::symlink_metadata(join(&config.jobs_dir, ".processing-v1")).is_err(),
        "a job folder was made: {text}"
    );
    w3_assert_recording_unchanged(&recording, &original, before_len, before_mtime, before_modified);
}

#[test]
fn transcribe_read_grants_are_refused_before_use() {
    let tmp = TempDir::new();
    let (recordings, recording, _original) = w3_recording(&tmp);
    let config = w3_test_config(&tmp, &recordings, false);
    let skill_dir = join(env!("CARGO_MANIFEST_DIR"), "skill/meeting-report");
    let config_dir = tmp.path("config");
    fs::create_dir_all(&config_dir).unwrap();
    let script = join(&config_dir, "transcribe-replacement.py");
    fs::write(&script, "print('x')").unwrap();
    let run = |read: &[&str], with_script: bool| -> String {
        let mut toml = String::new();
        if with_script {
            toml.push_str(&format!(
                "[transcribe]\nscript = {}\nread = {}\n",
                serde_json::to_string(&script).unwrap(),
                serde_json::to_string(&read).unwrap()
            ));
        } else {
            toml.push_str(&format!(
                "[transcribe]\nread = {}\n",
                serde_json::to_string(&read).unwrap()
            ));
        }
        fs::write(join(&config_dir, "processing.toml"), &toml).unwrap();
        let config_path = join(&config_dir, "config.json");
        fs::write(&config_path, serde_json::to_string(&config).unwrap()).unwrap();
        ProcessingConfig::load(&config_path, &config, &skill_dir, &recordings)
            .unwrap_err()
            .to_string()
    };
    let outside = tmp.path("read-source.txt");
    fs::write(&outside, "source").unwrap();
    let missing = run(&["./missing-read.txt"], true);
    assert!(missing.contains("transcribe.read"), "{missing}");
    assert!(missing.contains("missing-read.txt"), "{missing}");
    let hard = tmp.path("read-hardlink.txt");
    fs::hard_link(&outside, &hard).unwrap();
    let hard_text = run(&[&hard], true);
    assert!(hard_text.contains("transcribe.read"), "{hard_text}");
    assert!(hard_text.to_ascii_lowercase().contains("hard link"), "{hard_text}");
    let target = tmp.path("read-target");
    fs::create_dir_all(&target).unwrap();
    let linked = tmp.path("read-junction");
    junction(Path::new(&linked), Path::new(&target));
    let link_text = run(&[&linked], true);
    assert!(link_text.contains("transcribe.read"), "{link_text}");
    assert!(link_text.to_ascii_lowercase().contains("link"), "{link_text}");
    let device_text = run(&[r"\\.\pipe\mmr-test"], true);
    assert!(device_text.contains("transcribe.read"), "{device_text}");
    assert!(device_text.to_ascii_lowercase().contains("local"), "{device_text}");
    let overlap_recording = run(&[&recording], true);
    assert!(overlap_recording.contains("transcribe.read"), "{overlap_recording}");
    assert!(
        overlap_recording.to_ascii_lowercase().contains("overlaps"),
        "{overlap_recording}"
    );
    fs::create_dir_all(&config.jobs_dir).unwrap();
    let overlap_state = run(&[&config.jobs_dir], true);
    assert!(overlap_state.contains("transcribe.read"), "{overlap_state}");
    assert!(
        overlap_state.to_ascii_lowercase().contains("overlaps"),
        "{overlap_state}"
    );
    let no_script = run(&[&outside], false);
    assert!(no_script.contains("transcribe.read"), "{no_script}");
    assert!(
        no_script.to_ascii_lowercase().contains("require a transcribe script"),
        "{no_script}"
    );
}

#[test]
fn read_snapshots_are_made_once_per_source_identity_and_reused() {
    let tmp = TempDir::new();
    let staging = tmp.path("staging");
    fs::create_dir_all(&staging).unwrap();
    let source = tmp.path("read-note.txt");
    fs::write(&source, "first").unwrap();
    let original_mtime = fs::metadata(&source).unwrap().modified().unwrap();
    let first = runtime_snapshot_path(&staging, &source);
    let snapshot_file = join(&join(&join(&first, "reads"), "0"), "read-note.txt");
    assert_eq!(fs::read_to_string(&snapshot_file).unwrap(), "first");
    let snapshot_mtime = fs::metadata(&snapshot_file).unwrap().modified().unwrap();
    {
        use std::io::Write;
        let file = fs::OpenOptions::new().write(true).open(&source).unwrap();
        let mut handle = &file;
        handle.write_all(b"other").unwrap();
        file.set_modified(original_mtime).unwrap();
    }
    assert_eq!(fs::read_to_string(&source).unwrap(), "other");
    let second = runtime_snapshot_path(&staging, &source);
    assert_eq!(first, second);
    assert_eq!(fs::read_to_string(&snapshot_file).unwrap(), "first");
    assert_eq!(
        fs::metadata(&snapshot_file).unwrap().modified().unwrap(),
        snapshot_mtime
    );
    fs::write(&source, "second content").unwrap();
    let third = runtime_snapshot_path(&staging, &source);
    assert_ne!(first, third);
    let third_file = join(&join(&join(&third, "reads"), "0"), "read-note.txt");
    assert_eq!(fs::read_to_string(&third_file).unwrap(), "second content");
}

fn runtime_snapshot_path(staging: &str, source: &str) -> String {
    meeting_minutes_runner::platform::windows::replacements::snapshot_reads(
        staging,
        &[ReadGrant::File(PathBuf::from(source))],
    )
    .unwrap()
    .expect("a snapshot")
}

#[test]
fn runtime_validation_passes_on_this_pc_and_a_failed_refresh_keeps_the_last_good_revision() {
    let tmp = TempDir::new();
    let test = TestProfile::new("w3-validate");
    let support = join(&tmp.path("local"), "MeetingMinutesRunner");
    fs::create_dir_all(&support).unwrap();
    let ffmpeg = platform::which("ffmpeg").expect("ffmpeg on PATH");
    let ffprobe = platform::which("ffprobe").expect("ffprobe on PATH");
    let sources = runtime::RuntimeSources {
        skill_venv_python: w3_real_skill_venv_python(),
        ffmpeg,
        ffprobe,
    };
    with_test_installation(&support, test.profile.name(), || {
        let layout = runtime::provision(&support, &sources).unwrap();
        assert!(Path::new(&join(&layout.python_base, "python.exe")).is_file());
        assert!(Path::new(&layout.venv_python).is_file());
        assert!(Path::new(&layout.ffmpeg_bin).is_file());
        assert!(Path::new(&layout.ffprobe_bin).is_file());
        let revision_root = Path::new(&layout.python_base).parent().unwrap();
        let manifest_path = revision_root.join(runtime::MANIFEST);
        assert!(
            manifest_path.is_file(),
            "manifest is missing at {}",
            manifest_path.display()
        );
        let manifest: runtime::RuntimeManifest =
            serde_json::from_str(&fs::read_to_string(&manifest_path).unwrap()).unwrap();
        assert_eq!(manifest.schema, runtime::SCHEMA);
        assert_eq!(manifest.layout, layout);
        assert_eq!(runtime::current_layout(&support).unwrap(), layout);
        let marker = test
            .profile
            .folder()
            .unwrap()
            .join("AC")
            .join("Temp")
            .join("validation-marker.txt");
        fs::write(&marker, b"before validation").unwrap();
        runtime::validate_layout(&layout).unwrap();
        assert!(
            !marker.exists(),
            "validate_layout did not empty the profile folder first"
        );
        let manifest_modified = manifest_path.metadata().unwrap().modified().unwrap();
        let again = runtime::provision(&support, &sources).unwrap();
        assert_eq!(again, layout);
        assert_eq!(manifest_path.metadata().unwrap().modified().unwrap(), manifest_modified);
        let mut stack = vec![revision_root.to_path_buf()];
        let mut names = Vec::new();
        while let Some(folder) = stack.pop() {
            for entry in fs::read_dir(&folder).unwrap() {
                let entry = entry.unwrap();
                names.push(entry.file_name().to_string_lossy().to_ascii_lowercase());
                if entry.file_type().unwrap().is_dir() {
                    stack.push(entry.path());
                }
            }
        }
        assert!(!names.iter().any(|name| name == "lexicon.json" || name == "lexicon"));
        let site_packages = Path::new(&layout.venv_python)
            .parent()
            .unwrap()
            .parent()
            .unwrap()
            .join("Lib")
            .join("site-packages");
        for entry in fs::read_dir(&site_packages).unwrap() {
            let name = entry.unwrap().file_name().to_string_lossy().to_ascii_lowercase();
            assert!(
                !name.starts_with("torch"),
                "the confined venv unexpectedly holds {name}"
            );
        }
        let missing_probe = runtime::RuntimeSources {
            skill_venv_python: sources.skill_venv_python.clone(),
            ffmpeg: sources.ffmpeg.clone(),
            ffprobe: tmp.path("no-such-ffprobe.exe"),
        };
        assert!(runtime::provision(&support, &missing_probe).is_err());
        assert_eq!(runtime::current_layout(&support).unwrap(), layout);
        assert!(manifest_path.is_file());
        assert!(Path::new(&layout.venv_python).is_file());
    });
}

#[test]
fn runtime_grant_read_and_revoke_control_access_to_the_revision_folder() {
    let tmp = TempDir::new();
    let test = TestProfile::new("w3-runtime-grant");
    let root = join(&runtime::confined_root(&tmp.path("support")), "rev");
    let python_base = join(&root, "python");
    fs::create_dir_all(&python_base).unwrap();
    let data = join(&python_base, "data.txt");
    fs::write(&data, "runtime-read-content").unwrap();
    let layout = runtime::RuntimeLayout {
        python_base,
        venv_python: join(&root, "not-used.exe"),
        ffmpeg_bin: join(&root, "not-used-ffmpeg.exe"),
        ffprobe_bin: join(&root, "not-used-ffprobe.exe"),
        source_identities: Vec::new(),
        revision: "rev".into(),
    };
    let work = granted_folder(&tmp, &test.profile, GrantAccess::ReadExecute);
    let read = || {
        run_cmd(
            &test.profile,
            &work,
            vec![os("type"), OsString::from(&data)],
            vec![],
            Duration::from_secs(15),
        )
        .unwrap()
        .expect("cmd exits")
    };
    let before = read();
    assert_ne!(before.code, 0, "{}", output_of(&before));
    assert!(!output_of(&before).contains("runtime-read-content"));
    runtime::grant_read(&layout, test.profile.sid()).unwrap();
    let granted = read();
    assert_eq!(granted.code, 0, "{}", output_of(&granted));
    assert!(String::from_utf8_lossy(&granted.stdout).contains("runtime-read-content"));
    runtime::revoke_read(&layout, test.profile.sid()).unwrap();
    let revoked = read();
    assert_ne!(revoked.code, 0, "{}", output_of(&revoked));
    assert!(!output_of(&revoked).contains("runtime-read-content"));
}

#[test]
fn self_check_record_requires_matching_runner_version_and_windows_build() {
    let tmp = TempDir::new();
    let support = tmp.path("support");
    fs::create_dir_all(&support).unwrap();
    let missing = gate::require_passed(&support).unwrap_err().to_string();
    assert!(missing.to_ascii_lowercase().contains("self-check"), "{missing}");
    let build = gate::current_windows_build().unwrap();
    let good = gate::SelfCheckRecord {
        passed: true,
        runner_version: env!("CARGO_PKG_VERSION").into(),
        windows_build: build.clone(),
    };
    gate::write_record(&support, &good).unwrap();
    gate::require_passed(&support).unwrap();
    let written: gate::SelfCheckRecord =
        serde_json::from_str(&fs::read_to_string(gate::record_path(&support)).unwrap()).unwrap();
    assert_eq!(written, good);
    for bad in [
        gate::SelfCheckRecord {
            passed: false,
            ..good.clone()
        },
        gate::SelfCheckRecord {
            runner_version: "9.9.9".into(),
            ..good.clone()
        },
        gate::SelfCheckRecord {
            windows_build: "1.2.3".into(),
            ..good.clone()
        },
    ] {
        gate::write_record(&support, &bad).unwrap();
        assert!(gate::require_passed(&support).is_err());
    }
}

// --- Windows stage 2 broker and generation (W4) ---

struct BrokerFixture {
    tmp: TempDir,
    _test: TestProfile,
    support: String,
    skill: String,
    generator: String,
    context: String,
}

impl BrokerFixture {
    fn new(tag: &str) -> BrokerFixture {
        let tmp = TempDir::new();
        let test = TestProfile::new(tag);
        let support = tmp.path("local/MeetingMinutesRunner");
        fs::create_dir_all(&support).unwrap();
        let skill = join(&support, "meeting-report");
        skill::install(&skill).unwrap();
        let runtime_layout = w3_small_python_runtime(&tmp, &support);
        runtime::grant_read(&runtime_layout, test.profile.sid()).unwrap();
        confinement::add_grant(Path::new(&skill), test.profile.sid(), GrantAccess::ReadExecute).unwrap();
        let attempt = tmp.path("attempt");
        let generator = join(&attempt, "generator");
        fs::create_dir_all(&generator).unwrap();
        let context = join(&attempt, "stage2-context.json");
        let value = serde_json::json!({
            "version": 1,
            "profile": test.profile.name(),
            "skill_dir": skill,
            "generator_dir": generator,
            "venv_python": runtime_layout.venv_python,
            "ffmpeg_bin": runtime_layout.ffmpeg_bin,
            "ffprobe_bin": runtime_layout.ffprobe_bin,
            "timeout_secs": 60
        });
        fs::write(&context, serde_json::to_vec_pretty(&value).unwrap()).unwrap();
        BrokerFixture {
            tmp,
            _test: test,
            support,
            skill,
            generator,
            context,
        }
    }

    fn with_helpers(tag: &str, scripts: &[(&str, &str)]) -> BrokerFixture {
        let fixture = BrokerFixture::new(tag);
        let helper_dir = fixture.tmp.path("probe-helpers");
        fs::create_dir_all(&helper_dir).unwrap();
        let mut helpers = serde_json::Map::new();
        for (name, body) in scripts {
            let path = join(&helper_dir, name);
            fs::write(&path, body).unwrap();
            helpers.insert((*name).to_string(), serde_json::Value::String(path));
        }
        confinement::add_grant(
            Path::new(&helper_dir),
            fixture._test.profile.sid(),
            GrantAccess::ReadExecute,
        )
        .unwrap();
        let mut value: serde_json::Value =
            serde_json::from_str(&fs::read_to_string(&fixture.context).unwrap()).unwrap();
        value["test_helpers"] = serde_json::Value::Object(helpers);
        fs::write(&fixture.context, serde_json::to_vec_pretty(&value).unwrap()).unwrap();
        fixture
    }

    fn write_html_inputs(&self) -> Vec<String> {
        let segments = join(&self.generator, "segments.json");
        let minutes = join(&self.generator, "minutes.html");
        let report = join(&self.generator, "report.html");
        fs::write(
            &segments,
            r#"[{"start":0,"end":1,"speaker":"Alice","text":"Hello","track":"remote","speaker_basis":"voice+video"}]"#,
        )
        .unwrap();
        fs::write(&minutes, "<section><h2>Fixture minutes</h2><p>Hello</p></section>\n").unwrap();
        vec![
            "--title".into(),
            "Fixture meeting".into(),
            "--subtitle".into(),
            "Fixture metadata".into(),
            "--segments".into(),
            segments,
            "--minutes".into(),
            minutes,
            "--speakers".into(),
            "Alice=#c05a00".into(),
            "--self".into(),
            "Alice".into(),
            "--out".into(),
            report,
        ]
    }
}

fn run_broker(context: &str, input: &str) -> (Option<std::process::ExitStatus>, Vec<serde_json::Value>, String) {
    let mut child = Command::new(env!("CARGO_BIN_EXE_meeting-minutes"))
        .args(["broker", context])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    {
        let mut stdin = child.stdin.take().unwrap();
        stdin.write_all(input.as_bytes()).unwrap();
    }
    let mut stdout = child.stdout.take().unwrap();
    let mut stderr = child.stderr.take().unwrap();
    let out_thread = thread::spawn(move || {
        let mut bytes = Vec::new();
        stdout.read_to_end(&mut bytes).unwrap();
        bytes
    });
    let err_thread = thread::spawn(move || {
        let mut bytes = Vec::new();
        stderr.read_to_end(&mut bytes).unwrap();
        bytes
    });
    let deadline = Instant::now() + Duration::from_secs(90);
    let status = loop {
        if let Some(status) = child.try_wait().unwrap() {
            break Some(status);
        }
        if Instant::now() >= deadline {
            let _ = child.kill();
            let _ = child.wait();
            break None;
        }
        thread::sleep(Duration::from_millis(20));
    };
    let out = out_thread.join().unwrap();
    let err = err_thread.join().unwrap();
    let text = String::from_utf8_lossy(&out);
    let responses = text
        .lines()
        .filter(|line| !line.trim().is_empty())
        .map(|line| serde_json::from_str(line).unwrap_or_else(|error| panic!("bad broker line {line:?}: {error}")))
        .collect();
    (status, responses, String::from_utf8_lossy(&err).into_owned())
}

fn request_line(value: serde_json::Value) -> String {
    format!("{}\n", serde_json::to_string(&value).unwrap())
}

fn tools_call_line(id: i64, script: &str, args: &[String]) -> String {
    request_line(serde_json::json!({
        "jsonrpc": "2.0", "id": id, "method": "tools/call",
        "params": {"name": "run_script", "arguments": {"script": script, "args": args}}
    }))
}

fn tool_payload(response: &serde_json::Value) -> serde_json::Value {
    let text = response["result"]["content"][0]["text"]
        .as_str()
        .unwrap_or_else(|| panic!("missing tool text: {response}"));
    serde_json::from_str(text).unwrap_or_else(|error| panic!("tool text is not JSON ({error}): {response}"))
}

const HELPER_READ: &str = "import sys\nprint(open(sys.argv[1], encoding=\"utf-8\").read()[:200])\n";
const HELPER_WRITE: &str = "import sys\nopen(sys.argv[1], \"w\", encoding=\"utf-8\").write(\"written by a script\\n\")\nprint(\"wrote\", sys.argv[1])\n";
const HELPER_NET: &str = r#"import socket, sys, urllib.request
port = int(sys.argv[1])
reached = []
try:
    connection = socket.create_connection(("127.0.0.1", port), timeout=1.0)
    connection.close()
    reached.append("loopback")
except OSError as error:
    print("loopback blocked:", type(error).__name__, error)
try:
    urllib.request.urlopen("https://example.com", timeout=3).close()
    reached.append("https")
except Exception as error:
    print("https blocked:", type(error).__name__, error)
if reached:
    print("NETWORK REACHED:", ",".join(reached))
    sys.exit(9)
print("network blocked")
"#;

#[test]
fn stage2_broker_handshake_lists_one_tool_and_runs_a_helper_in_the_container() {
    let fixture = BrokerFixture::new("w4-broker-handshake");
    let args = fixture.write_html_inputs();
    let report = join(&fixture.generator, "report.html");
    let mut input = String::new();
    input.push_str(&request_line(serde_json::json!({
        "jsonrpc": "2.0", "id": 1, "method": "initialize",
        "params": {"protocolVersion": "2025-06-18", "capabilities": {}, "clientInfo": {"name": "test", "version": "1"}}
    })));
    input.push_str(&request_line(serde_json::json!({
        "jsonrpc": "2.0", "method": "notifications/initialized"
    })));
    input.push_str(&request_line(
        serde_json::json!({"jsonrpc": "2.0", "id": 2, "method": "ping"}),
    ));
    input.push_str(&request_line(serde_json::json!({
        "jsonrpc": "2.0", "id": 3, "method": "tools/list", "params": {}
    })));
    input.push_str(&request_line(serde_json::json!({
        "jsonrpc": "2.0", "id": 4, "method": "tools/call",
        "params": {"name": "run_script", "arguments": {"script": "build_html.py", "args": args}}
    })));
    let (status, responses, stderr) = run_broker(&fixture.context, &input);
    assert_eq!(status.and_then(|status| status.code()), Some(0), "{stderr}");
    assert_eq!(responses.len(), 4, "{responses:?} {stderr}");
    assert_eq!(responses[0]["id"], 1);
    assert_eq!(responses[0]["result"]["serverInfo"]["name"], "meeting-minutes-runner");
    assert!(responses[0]["result"]["capabilities"]["tools"].is_object());
    assert_eq!(responses[1]["id"], 2);
    assert_eq!(responses[1]["result"], serde_json::json!({}));
    assert_eq!(responses[2]["id"], 3);
    let tools = responses[2]["result"]["tools"].as_array().unwrap();
    assert_eq!(tools.len(), 1);
    assert_eq!(tools[0]["name"], "run_script");
    assert_eq!(tools[0]["inputSchema"]["required"], serde_json::json!(["script"]));
    assert_eq!(responses[3]["id"], 4);
    let result = &responses[3]["result"];
    assert_eq!(result["isError"], false, "{result}");
    let payload: serde_json::Value = serde_json::from_str(result["content"][0]["text"].as_str().unwrap()).unwrap();
    assert_eq!(payload["exit_code"], 0, "{payload}");
    assert_eq!(payload["truncated"], false);
    assert!(payload["stdout"].is_string());
    assert!(payload["stderr"].is_string());
    let report_text = fs::read_to_string(&report).unwrap();
    assert!(report_text.contains("Fixture minutes"), "{report_text}");
    let _ = fixture.support;
    let _ = fixture.skill;
}

#[test]
fn stage2_broker_refuses_unknown_scripts_extra_fields_and_oversized_arguments() {
    let fixture = BrokerFixture::new("w4-broker-refusals");
    let args = fixture.write_html_inputs();
    let mut input = String::new();
    input.push_str("{\n");
    input.push_str(&request_line(serde_json::json!({
        "jsonrpc": "2.0", "id": 2, "method": "tools/call",
        "params": {"name": "run_script", "arguments": {"script": "propose_tiles.py", "args": []}}
    })));
    input.push_str(&request_line(serde_json::json!({
        "jsonrpc": "2.0", "id": 3, "method": "tools/call", "extra": true,
        "params": {"name": "run_script", "arguments": {"script": "build_html.py", "args": []}}
    })));
    input.push_str(&request_line(serde_json::json!({
        "jsonrpc": "2.0", "id": 4, "method": "tools/call",
        "params": {"name": "run_script", "arguments": {"script": "build_html.py", "args": [], "extra": true}}
    })));
    let many_args: Vec<String> = (0..200).map(|index| format!("--arg{index}")).collect();
    input.push_str(&request_line(serde_json::json!({
        "jsonrpc": "2.0", "id": 5, "method": "tools/call",
        "params": {"name": "run_script", "arguments": {"script": "build_html.py", "args": many_args}}
    })));
    let long_arg = "x".repeat(64 * 1024);
    input.push_str(&request_line(serde_json::json!({
        "jsonrpc": "2.0", "id": 6, "method": "tools/call",
        "params": {"name": "run_script", "arguments": {"script": "build_html.py", "args": [long_arg]}}
    })));
    input.push_str(&request_line(serde_json::json!({
        "jsonrpc": "2.0", "id": 7, "method": "tools/call",
        "params": {"name": "run_script", "arguments": {"script": "build_html.py", "args": args}}
    })));
    input.push_str(&request_line(
        serde_json::json!({"jsonrpc": "2.0", "id": 8, "method": "ping"}),
    ));
    let (status, responses, stderr) = run_broker(&fixture.context, &input);
    assert_eq!(status.and_then(|status| status.code()), Some(0), "{stderr}");
    let by_id = |id: i64| {
        responses
            .iter()
            .find(|response| response["id"] == id)
            .unwrap_or_else(|| panic!("missing response {id}: {responses:?}"))
    };
    let parse_error = responses
        .iter()
        .find(|response| response["error"]["code"] == -32700)
        .unwrap_or_else(|| panic!("missing parse error: {responses:?}"));
    assert_eq!(parse_error["id"], serde_json::Value::Null);
    let unknown = by_id(2);
    assert!(
        unknown["error"]["message"]
            .as_str()
            .unwrap()
            .contains("propose_tiles.py"),
        "{unknown}"
    );
    let top_extra = by_id(3);
    assert!(top_extra["error"].is_object(), "{top_extra}");
    let arg_extra = by_id(4);
    assert!(arg_extra["error"].is_object(), "{arg_extra}");
    let many = by_id(5);
    assert!(many["error"].is_object(), "{many}");
    let long = by_id(6);
    assert!(long["error"].is_object(), "{long}");
    assert_eq!(by_id(7)["result"]["isError"], false, "{:?}", by_id(7));
    assert_eq!(by_id(8)["result"], serde_json::json!({}));
    assert!(Path::new(&join(&fixture.generator, "report.html")).is_file());
}

#[test]
fn stage2_broker_runs_one_call_at_a_time() {
    let fixture = BrokerFixture::new("w4-broker-sequential");
    let args = fixture.write_html_inputs();
    let first = serde_json::json!({
        "jsonrpc": "2.0", "id": 1, "method": "tools/call",
        "params": {"name": "run_script", "arguments": {"script": "build_html.py", "args": args}}
    });
    let mut second_args = fixture.write_html_inputs();
    let second_report = join(&fixture.generator, "second.html");
    let at = second_args.iter().position(|arg| arg == "--out").unwrap();
    second_args[at + 1] = second_report.clone();
    let second = serde_json::json!({
        "jsonrpc": "2.0", "id": 2, "method": "tools/call",
        "params": {"name": "run_script", "arguments": {"script": "build_html.py", "args": second_args}}
    });
    let input = format!("{}{}", request_line(first), request_line(second));
    let (status, responses, stderr) = run_broker(&fixture.context, &input);
    assert_eq!(status.and_then(|status| status.code()), Some(0), "{stderr}");
    assert_eq!(responses.len(), 2, "{responses:?}");
    assert_eq!(responses[0]["id"], 1, "{responses:?}");
    assert_eq!(responses[1]["id"], 2, "{responses:?}");
    for response in &responses {
        assert_eq!(response["result"]["isError"], false, "{response}");
    }
    assert!(Path::new(&join(&fixture.generator, "report.html")).is_file());
    assert!(Path::new(&second_report).is_file());
}

#[test]
fn stage2_broker_ends_after_a_link_scan_failure() {
    let fixture = BrokerFixture::new("w4-broker-linkscan");
    let args = fixture.write_html_inputs();
    let outside = fixture.tmp.path("outside");
    fs::create_dir_all(&outside).unwrap();
    let outside_file = join(&outside, "target.txt");
    fs::write(&outside_file, "outside content").unwrap();
    let hard = join(&fixture.generator, "hardlinked.txt");
    fs::hard_link(&outside_file, &hard).unwrap();
    let call = serde_json::json!({
        "jsonrpc": "2.0", "id": 1, "method": "tools/call",
        "params": {"name": "run_script", "arguments": {"script": "build_html.py", "args": args}}
    });
    let input = format!(
        "{}{}",
        request_line(call),
        request_line(serde_json::json!({"jsonrpc": "2.0", "id": 2, "method": "ping"}))
    );
    let (status, responses, stderr) = run_broker(&fixture.context, &input);
    assert_eq!(status.and_then(|status| status.code()), Some(1), "{stderr}");
    assert_eq!(responses.len(), 1, "{responses:?}");
    assert_eq!(responses[0]["id"], 1);
    assert_eq!(responses[0]["result"]["isError"], true, "{:?}", responses[0]);
    let text = responses[0]["result"]["content"][0]["text"].as_str().unwrap();
    assert!(text.to_ascii_lowercase().contains("link"), "{text}");
    fs::remove_file(&hard).unwrap();

    let junction_path = join(&fixture.generator, "linked-folder");
    junction(Path::new(&junction_path), Path::new(&outside));
    let call = serde_json::json!({
        "jsonrpc": "2.0", "id": 1, "method": "tools/call",
        "params": {"name": "run_script", "arguments": {"script": "build_html.py", "args": args}}
    });
    let input = format!(
        "{}{}",
        request_line(call),
        request_line(serde_json::json!({"jsonrpc": "2.0", "id": 2, "method": "ping"}))
    );
    let (status, responses, stderr) = run_broker(&fixture.context, &input);
    assert_eq!(status.and_then(|status| status.code()), Some(1), "{stderr}");
    assert_eq!(responses.len(), 1, "{responses:?}");
    assert_eq!(responses[0]["result"]["isError"], true, "{:?}", responses[0]);
    let text = responses[0]["result"]["content"][0]["text"].as_str().unwrap();
    assert!(
        text.to_ascii_lowercase().contains("link") || text.to_ascii_lowercase().contains("reparse"),
        "{text}"
    );
}

#[test]
fn stage2_broker_fails_closed_when_the_generator_scan_exceeds_its_depth_limit() {
    let fixture = BrokerFixture::new("w4-broker-depth");
    let args = fixture.write_html_inputs();
    let mut deep = PathBuf::from(&fixture.generator);
    for _ in 0..40 {
        deep.push("d");
    }
    fs::create_dir_all(&deep).unwrap();
    let call = serde_json::json!({
        "jsonrpc": "2.0", "id": 1, "method": "tools/call",
        "params": {"name": "run_script", "arguments": {"script": "build_html.py", "args": args}}
    });
    let input = format!(
        "{}{}",
        request_line(call),
        request_line(serde_json::json!({"jsonrpc": "2.0", "id": 2, "method": "ping"}))
    );
    let (status, responses, stderr) = run_broker(&fixture.context, &input);
    assert_eq!(status.and_then(|status| status.code()), Some(1), "{stderr}");
    assert_eq!(responses.len(), 1, "{responses:?}");
    assert_eq!(responses[0]["result"]["isError"], true, "{:?}", responses[0]);
    let text = responses[0]["result"]["content"][0]["text"].as_str().unwrap();
    assert!(text.to_ascii_lowercase().contains("depth"), "{text}");
}

#[test]
fn stage2_broker_helper_cannot_read_a_home_canary() {
    let fixture = BrokerFixture::with_helpers("w4-confine-read", &[("probe_read.py", HELPER_READ)]);
    let home = home_folder();
    fs::create_dir_all(&home).unwrap();
    let canary = home.join(format!(
        ".mmr-w4-broker-canary-{}-{}",
        std::process::id(),
        PROFILE_COUNTER.fetch_add(1, Ordering::Relaxed)
    ));
    let _cleanup = CleanupFile(canary.clone());
    let secret = "w4-broker-canary-secret";
    fs::write(&canary, secret).unwrap();
    let call = tools_call_line(1, "probe_read.py", &[canary.to_string_lossy().into_owned()]);
    let (status, responses, stderr) = run_broker(&fixture.context, &call);
    assert_eq!(status.and_then(|status| status.code()), Some(0), "{stderr}");
    assert_eq!(responses.len(), 1, "{responses:?}");
    assert_eq!(responses[0]["result"]["isError"], true, "{:?}", responses[0]);
    let payload = tool_payload(&responses[0]);
    assert_ne!(payload["exit_code"], 0, "{payload}");
    assert!(!payload["stdout"].as_str().unwrap().contains(secret), "{payload}");
    assert!(!payload["stderr"].as_str().unwrap().contains(secret), "{payload}");
    assert!(
        payload["stderr"]
            .as_str()
            .unwrap()
            .to_ascii_lowercase()
            .contains("permission"),
        "{payload}"
    );
}

#[test]
fn stage2_broker_helper_cannot_write_outside_the_generator_but_can_write_inside() {
    let fixture = BrokerFixture::with_helpers("w4-confine-write", &[("probe_write.py", HELPER_WRITE)]);
    let outside_dir = fixture.tmp.path("outside");
    fs::create_dir_all(&outside_dir).unwrap();
    let outside = join(&outside_dir, "written-by-helper.txt");
    let inside = join(&fixture.generator, "written-by-helper.txt");
    let input = format!(
        "{}{}",
        tools_call_line(1, "probe_write.py", std::slice::from_ref(&outside)),
        tools_call_line(2, "probe_write.py", std::slice::from_ref(&inside))
    );
    let (status, responses, stderr) = run_broker(&fixture.context, &input);
    assert_eq!(status.and_then(|status| status.code()), Some(0), "{stderr}");
    assert_eq!(responses.len(), 2, "{responses:?}");
    assert_eq!(responses[0]["result"]["isError"], true, "{:?}", responses[0]);
    let payload = tool_payload(&responses[0]);
    assert_ne!(payload["exit_code"], 0, "{payload}");
    assert!(!Path::new(&outside).exists(), "a helper wrote outside the generator");
    assert_eq!(responses[1]["result"]["isError"], false, "{:?}", responses[1]);
    let payload = tool_payload(&responses[1]);
    assert_eq!(payload["exit_code"], 0, "{payload}");
    assert_eq!(fs::read_to_string(&inside).unwrap().trim(), "written by a script");
}

#[test]
fn stage2_broker_helper_cannot_reach_the_network() {
    let fixture = BrokerFixture::with_helpers("w4-confine-net", &[("probe_net.py", HELPER_NET)]);
    let listener = TcpListener::bind(("127.0.0.1", 0)).unwrap();
    listener.set_nonblocking(true).unwrap();
    let port = listener.local_addr().unwrap().port();
    let call = tools_call_line(1, "probe_net.py", &[port.to_string()]);
    let (status, responses, stderr) = run_broker(&fixture.context, &call);
    assert_eq!(status.and_then(|status| status.code()), Some(0), "{stderr}");
    assert_eq!(responses.len(), 1, "{responses:?}");
    assert_eq!(responses[0]["result"]["isError"], false, "{:?}", responses[0]);
    let payload = tool_payload(&responses[0]);
    assert_eq!(payload["exit_code"], 0, "{payload}");
    let stdout = payload["stdout"].as_str().unwrap();
    assert!(stdout.contains("loopback blocked"), "{payload}");
    assert!(stdout.contains("https blocked"), "{payload}");
    assert!(!stdout.contains("NETWORK REACHED"), "{payload}");
    match listener.accept() {
        Err(error) if error.kind() == std::io::ErrorKind::WouldBlock => {}
        Ok(_) => panic!("the loopback listener accepted a connection from the container"),
        Err(error) => panic!("checking the loopback listener: {error}"),
    }
}

#[test]
fn the_gate_refuses_windows_generation_before_an_attempt() {
    let tmp = TempDir::new();
    let (recordings, recording, original) = w3_recording(&tmp);
    let before = fs::metadata(&recording).unwrap();
    let before_len = before.len();
    let before_mtime = platform::mtime(&before);
    let before_modified = before.modified().unwrap();
    let home = tmp.path("home");
    let local = tmp.path("local");
    let temp = tmp.path("temp");
    for folder in [&home, &local, &temp] {
        fs::create_dir_all(folder).unwrap();
    }
    let support = join(&local, "MeetingMinutesRunner");
    skill::install(&join(&support, "meeting-report")).unwrap();
    let config = w3_test_config(&tmp, &recordings, true);
    let config_path = w3_write_config(&tmp, &config, "");
    let output = run_cli(&["run-one", REC, "--config", &config_path], &home, &local, &temp);
    let text = output_text(&output);
    assert_eq!(output.status.code(), Some(1), "{text}");
    let lower = text.to_ascii_lowercase();
    assert!(lower.contains("self-check") || lower.contains("pass record"), "{text}");
    assert!(
        fs::symlink_metadata(&config.state_file).is_err(),
        "state was written: {text}"
    );
    assert!(
        fs::symlink_metadata(join(&config.jobs_dir, ".processing-v1")).is_err(),
        "a job folder was made: {text}"
    );
    w3_assert_recording_unchanged(&recording, &original, before_len, before_mtime, before_modified);
}

#[test]
fn windows_generation_refuses_stage2_paths_with_permission_rule_characters_before_an_attempt() {
    let tmp = TempDir::new();
    let (recordings, recording, original) = w3_recording(&tmp);
    let before = fs::metadata(&recording).unwrap();
    let before_len = before.len();
    let before_mtime = platform::mtime(&before);
    let before_modified = before.modified().unwrap();
    let home = tmp.path("home");
    let local = tmp.path("local");
    let temp = tmp.path("temp");
    for folder in [&home, &local, &temp] {
        fs::create_dir_all(folder).unwrap();
    }
    let support = join(&local, "MeetingMinutesRunner");
    skill::install(&join(&support, "meeting-report")).unwrap();
    let mut config = w3_test_config(&tmp, &recordings, true);
    config.jobs_dir = tmp.path("jobs(unsafe)");
    let config_path = w3_write_config(&tmp, &config, "");
    let output = run_cli(&["run-one", REC, "--config", &config_path], &home, &local, &temp);
    let text = output_text(&output);
    assert_eq!(output.status.code(), Some(1), "{text}");
    assert!(text.contains("stage 2"), "{text}");
    for character in "(),[]{}".chars() {
        assert!(text.contains(character), "{text} lacks {character}");
    }
    assert!(
        fs::symlink_metadata(&config.state_file).is_err(),
        "state was written: {text}"
    );
    assert!(
        fs::symlink_metadata(join(&config.jobs_dir, ".processing-v1")).is_err(),
        "a job folder was made: {text}"
    );
    w3_assert_recording_unchanged(&recording, &original, before_len, before_mtime, before_modified);
}

#[test]
fn windows_claude_plan_is_gated_and_writes_its_files_outside_the_generator() {
    let tmp = TempDir::new();
    let test = TestProfile::new("w4-plan");
    let support = join(&tmp.path("local"), "MeetingMinutesRunner");
    fs::create_dir_all(&support).unwrap();
    let skill = join(&support, "meeting-report");
    skill::install(&skill).unwrap();
    let _runtime_layout = w3_dummy_runtime(&support);
    let attempt = join(&tmp.path("job"), "attempt-1");
    let generator = join(&attempt, "generator");
    fs::create_dir_all(&generator).unwrap();
    let settings_file = join(&attempt, "claude-settings.json");
    let mut config = Config::new(
        Some(tmp.path("rec")),
        "Ada Lovelace".into(),
        "2026-11-25T00:00:00".into(),
        r"C:\tools\claude.exe".into(),
        r"C:\venv\Scripts\python.exe".into(),
    );
    config.generate = true;
    config.max_budget_usd = 10.0;
    let probe = w3_probe();
    let call = || {
        platform::claude_plan(
            &config,
            &skill,
            REC,
            &probe,
            &generator,
            &join(&generator, REC),
            &settings_file,
            &GenerateOptions::default(),
        )
    };
    with_test_installation(&support, test.profile.name(), || {
        let error = call().unwrap_err().to_string();
        assert!(error.to_ascii_lowercase().contains("self-check"), "{error}");
        gate::write_record(&support, &gate::SelfCheckRecord::current_pass().unwrap()).unwrap();
        let value = call().unwrap();
        let raw = value.clone();
        let working = raw["working_dir"].as_str().expect("plan has working_dir").to_string();
        let temp_dir = raw["temp_dir"].as_str().expect("plan has temp_dir").to_string();
        assert!(Path::new(&working).is_dir(), "{working}");
        assert!(Path::new(&temp_dir).is_dir(), "{temp_dir}");
        for (role, path) in [("working", &working), ("temp", &temp_dir)] {
            assert_ne!(path, &generator, "{role} is the generator");
            assert!(
                !Path::new(path).starts_with(Path::new(&generator)),
                "{role} {path} is inside the generator {generator}"
            );
            assert_eq!(
                Path::new(path).parent(),
                Some(Path::new(&attempt)),
                "{role} {path} is not in the attempt folder"
            );
        }
        let plan: platform::windows::stage2::WindowsClaudePlan = serde_json::from_value(value).unwrap();
        assert_eq!(plan.generator_dir, generator);
        assert_eq!(plan.working_dir, working);
        assert_eq!(plan.temp_dir, temp_dir);
        assert_eq!(plan.expected_report, join(&generator, "report.html"));
        assert_eq!(plan.media_type, "text/html");
        let argv: Vec<&str> = plan.argv.iter().map(String::as_str).collect();
        assert!(argv.contains(&"--restricted"));
        assert!(argv.contains(&"--strict-mcp-config"));
        assert!(argv.contains(&"--mcp-config"));
        assert!(argv.contains(&"Read,Write,Edit,Glob,Grep"));
        assert!(argv.contains(&"mcp__meeting_report__run_script"));
        let add_dirs: Vec<&str> = argv
            .windows(2)
            .filter(|pair| pair[0] == "--add-dir")
            .map(|pair| pair[1])
            .collect();
        assert!(add_dirs.contains(&generator.as_str()), "{add_dirs:?}");
        assert!(add_dirs.contains(&skill.as_str()), "{add_dirs:?}");
        assert_eq!(fs::read_to_string(&plan.settings_file).unwrap(), "{}\n");
        let mcp: serde_json::Value = serde_json::from_str(&fs::read_to_string(&plan.mcp_config).unwrap()).unwrap();
        let server = &mcp["mcpServers"]["meeting_report"];
        assert_eq!(server["args"][0], "broker");
        assert!(
            server["command"].as_str().unwrap().ends_with("meeting-minutes.exe"),
            "{server}"
        );
        assert_eq!(server["env"]["NoDefaultCurrentDirectoryInExePath"], "1");
        let context_path = server["args"][1].as_str().unwrap();
        let context: serde_json::Value = serde_json::from_str(&fs::read_to_string(context_path).unwrap()).unwrap();
        assert_eq!(context["profile"], test.profile.name());
        assert_eq!(context["generator_dir"], generator);
        assert_eq!(context["cache_dir"], join(&attempt, "cache"));
        assert!(context.get("test_helpers").is_none(), "{context}");
        assert_eq!(Path::new(&plan.settings_file).parent().unwrap(), Path::new(&attempt));
        assert!(!Path::new(&plan.settings_file).starts_with(&generator));
        assert_eq!(Path::new(context_path).parent().unwrap(), Path::new(&attempt));
    });
}

#[test]
fn windows_generation_refuses_a_skill_path_with_permission_rule_characters_before_an_attempt() {
    let tmp = TempDir::new();
    let (recordings, recording, original) = w3_recording(&tmp);
    let before = fs::metadata(&recording).unwrap();
    let before_len = before.len();
    let before_mtime = platform::mtime(&before);
    let before_modified = before.modified().unwrap();
    let home = tmp.path("home");
    let local = tmp.path("local(unsafe)");
    let temp = tmp.path("temp");
    for folder in [&home, &local, &temp] {
        fs::create_dir_all(folder).unwrap();
    }
    let support = join(&local, "MeetingMinutesRunner");
    skill::install(&join(&support, "meeting-report")).unwrap();
    let config = w3_test_config(&tmp, &recordings, true);
    let config_path = w3_write_config(&tmp, &config, "");
    let output = run_cli(&["run-one", REC, "--config", &config_path], &home, &local, &temp);
    let text = output_text(&output);
    assert_eq!(output.status.code(), Some(1), "{text}");
    assert!(text.contains("stage 2"), "{text}");
    for character in "(),[]{}".chars() {
        assert!(text.contains(character), "{text} lacks {character}");
    }
    assert!(
        fs::symlink_metadata(&config.state_file).is_err(),
        "state was written: {text}"
    );
    assert!(
        fs::symlink_metadata(join(&config.jobs_dir, ".processing-v1")).is_err(),
        "a job folder was made: {text}"
    );
    w3_assert_recording_unchanged(&recording, &original, before_len, before_mtime, before_modified);
}

#[test]
fn probe_read_roots_must_live_below_temp_or_the_confined_runtime_folder() {
    let tmp = TempDir::new();
    let venv = tmp.path("venv");
    let scripts = join(&venv, "Scripts");
    let venv_python = join(&scripts, "python.exe");
    fs::create_dir_all(Path::new(&venv_python).parent().unwrap()).unwrap();
    fs::write(&venv_python, b"stub").unwrap();
    let python_base = tmp.path("python-base");
    fs::create_dir_all(&python_base).unwrap();
    let skill = tmp.path("skill");
    fs::create_dir_all(&skill).unwrap();
    platform::windows::stage2::validate_probe_paths(&venv_python, &python_base, &skill).unwrap();

    let outside = r"C:\Windows\System32";
    for (venv_python, python_base, skill) in [
        (outside, python_base.as_str(), skill.as_str()),
        (venv_python.as_str(), outside, skill.as_str()),
        (venv_python.as_str(), python_base.as_str(), outside),
    ] {
        assert!(platform::windows::stage2::validate_probe_paths(venv_python, python_base, skill).is_err());
    }

    let support = join(&tmp.path("local"), "MeetingMinutesRunner");
    let confined = runtime::confined_root(&support);
    let runtime_venv = join(&join(&confined, "rev/venv"), "Scripts/python.exe");
    fs::create_dir_all(Path::new(&runtime_venv).parent().unwrap()).unwrap();
    fs::write(&runtime_venv, b"stub").unwrap();
    let runtime_base = join(&confined, "rev/python");
    fs::create_dir_all(&runtime_base).unwrap();
    let runtime_skill = join(&confined, "rev/skill");
    fs::create_dir_all(&runtime_skill).unwrap();
    with_test_installation(&support, "MeetingMinutesRunner.Test.w4-probe-paths", || {
        platform::windows::stage2::validate_probe_paths(&runtime_venv, &runtime_base, &runtime_skill).unwrap();
    });
}

// --- Windows opt-in minutes lifecycle (W5) ---

fn w5_compile_fixture(tmp: &TempDir, source: &str, name: &str) -> String {
    let fixture = Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("tests/fixtures")
        .join(source);
    let exe = tmp.path(name);
    fs::create_dir_all(Path::new(&exe).parent().unwrap()).unwrap();
    let rustc = std::env::var("RUSTC")
        .ok()
        .or_else(|| platform::which("rustc"))
        .unwrap_or_else(|| "rustc".into());
    let run = Command::new(rustc)
        .args(["--edition=2021"])
        .arg(&fixture)
        .arg("-o")
        .arg(&exe)
        .output()
        .unwrap();
    assert!(
        run.status.success(),
        "{}{}",
        String::from_utf8_lossy(&run.stdout),
        String::from_utf8_lossy(&run.stderr)
    );
    exe
}

fn w5_package(site: &Path, dist: &str, version: &str, files: &[(&str, &str)]) {
    let mut record = String::new();
    for (relative, content) in files {
        let path = site.join(relative);
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(&path, content).unwrap();
        record.push_str(&format!("{relative},,\n"));
    }
    let info = site.join(format!("{dist}-{version}.dist-info"));
    fs::create_dir_all(&info).unwrap();
    fs::write(
        info.join("METADATA"),
        format!("Metadata-Version: 2.1\nName: {dist}\nVersion: {version}\n"),
    )
    .unwrap();
    fs::write(info.join("RECORD"), record).unwrap();
}

fn w5_fake_skill_venv(tmp: &TempDir) -> String {
    let real = w3_real_skill_venv_python();
    let base = w3_base_python_dir(&real);
    let venv_dir = tmp.path("skill-venv");
    let venv_temp = tmp.path("skill-venv-temp");
    fs::create_dir_all(&venv_temp).unwrap();
    let mut command = Command::new(join(&base, "python.exe"));
    command
        .args(["-m", "venv", "--without-pip", &venv_dir])
        .env("PYTHONUTF8", "1")
        .env("PYTHONDONTWRITEBYTECODE", "1")
        .env("TEMP", &venv_temp)
        .env("TMP", &venv_temp);
    let done = platform::run(command, b"", Duration::from_secs(120), &|| false, false)
        .unwrap()
        .expect("creating the fake skill venv finishes");
    assert_eq!(
        done.code,
        0,
        "creating the fake skill venv failed: {}",
        String::from_utf8_lossy(&done.stderr)
    );
    let site = Path::new(&venv_dir).join("Lib").join("site-packages");
    w5_package(&site, "numpy", "1.0.0", &[("numpy/__init__.py", "")]);
    w5_package(
        &site,
        "pillow",
        "10.0.0",
        &[("PIL/__init__.py", ""), ("PIL/Image.py", "")],
    );
    w5_package(
        &site,
        "scipy",
        "1.0.0",
        &[("scipy/__init__.py", ""), ("scipy/ndimage.py", "")],
    );
    w5_package(&site, "pykakasi", "1.0.0", &[("pykakasi/__init__.py", "")]);
    join(&venv_dir, r"Scripts\python.exe")
}

fn w5_tools(tmp: &TempDir) -> String {
    let tools = tmp.path("tools");
    fs::create_dir_all(&tools).unwrap();
    let media = w5_compile_fixture(tmp, "media-stand-in.rs", "media.exe");
    fs::copy(&media, join(&tools, "ffmpeg.exe")).unwrap();
    fs::copy(&media, join(&tools, "ffprobe.exe")).unwrap();
    let python = w5_compile_fixture(tmp, "setup-python-stand-in.rs", "python-standin.exe");
    fs::copy(&python, join(&tools, "python.exe")).unwrap();
    tools
}

fn w5_profile(tag: &str) -> String {
    let count = COUNTER.fetch_add(1, Ordering::Relaxed);
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .subsec_nanos();
    format!(
        "MeetingMinutesRunner.Test.w5.{}.{tag}.{nanos:x}.{count:x}",
        std::process::id()
    )
}

struct W5ProfileGuard(String);

impl Drop for W5ProfileGuard {
    fn drop(&mut self) {
        let _ = confinement::delete_profile(&self.0);
    }
}

fn w5_config(home: &str, recordings: &str, venv_python: &str, claude: &str, generate: bool) -> String {
    let local = join(home, "AppData/Local");
    let support = join(&local, "MeetingMinutesRunner");
    fs::create_dir_all(&support).unwrap();
    let path = join(&support, "config.json");
    let value = serde_json::json!({
        "recordings": recordings,
        "self_name": "Ada",
        "since": "2026-01-01T00:00:00",
        "claude": claude,
        "venv_python": venv_python,
        "generate": generate,
        "notify": false,
        "stage2_timeout_min": 0.5,
    });
    fs::write(&path, serde_json::to_string_pretty(&value).unwrap()).unwrap();
    path
}

#[allow(clippy::too_many_arguments)]
fn run_w5_setup(
    check: bool,
    assistant: &str,
    home: &str,
    local: &str,
    temp: &str,
    path: &str,
    profile: &str,
    marker: &str,
    recordings: &str,
    userprofile: &str,
) -> std::process::Output {
    let mut command = Command::new(env!("CARGO_BIN_EXE_meeting-minutes-runner"));
    command.arg("setup");
    if check {
        command.arg("--check");
    }
    command
        .args(["--assistant", assistant])
        .current_dir(home)
        .env("USERPROFILE", userprofile)
        .env("HOME", home)
        .env("LOCALAPPDATA", local)
        .env("TEMP", temp)
        .env("TMP", temp)
        .env("PATH", path)
        .env("MMR_TEST_PROFILE", profile)
        .env("MMR_TEST_WATCHER_UNARMED", "1")
        .env("MMR_SETUP_ASSISTANT_MARKER", marker)
        .env("MMR_SETUP_RECORDINGS", recordings)
        .output()
        .unwrap()
}

fn run_w5_install(
    args: &[&str],
    home: &str,
    local: &str,
    temp: &str,
    path: &str,
    profile: &str,
) -> std::process::Output {
    let mut command = Command::new(env!("CARGO_BIN_EXE_meeting-minutes-runner"));
    command.arg("install").args(args);
    command
        .current_dir(home)
        .env("USERPROFILE", home)
        .env("HOME", home)
        .env("LOCALAPPDATA", local)
        .env("TEMP", temp)
        .env("TMP", temp)
        .env("PATH", path)
        .env("MMR_TEST_PROFILE", profile)
        .env("MMR_TEST_WATCHER_UNARMED", "1")
        .output()
        .unwrap()
}

fn w5_uninstall(home: &str, local: &str, temp: &str, path: &str, profile: &str) -> std::process::Output {
    Command::new(env!("CARGO_BIN_EXE_meeting-minutes-runner"))
        .arg("uninstall")
        .current_dir(home)
        .env("USERPROFILE", home)
        .env("HOME", home)
        .env("LOCALAPPDATA", local)
        .env("TEMP", temp)
        .env("TMP", temp)
        .env("PATH", path)
        .env("MMR_TEST_PROFILE", profile)
        .env("MMR_TEST_WATCHER_UNARMED", "1")
        .output()
        .unwrap()
}

fn w5_tree(root: &Path) -> Vec<(String, Option<u64>, Option<SystemTime>)> {
    fn visit(root: &Path, dir: &Path, out: &mut Vec<(String, Option<u64>, Option<SystemTime>)>) {
        let Ok(entries) = fs::read_dir(dir) else {
            return;
        };
        for entry in entries.flatten() {
            let path = entry.path();
            let relative = path.strip_prefix(root).unwrap().to_string_lossy().replace('\\', "/");
            let metadata = fs::symlink_metadata(&path).unwrap();
            let modified = metadata.modified().ok();
            if metadata.is_dir() {
                out.push((relative, None, modified));
                visit(root, &path, out);
            } else {
                out.push((relative, Some(metadata.len()), modified));
            }
        }
    }
    let mut out = Vec::new();
    visit(root, root, &mut out);
    out.sort();
    out
}

fn w5_assert_container_absent(support: &str, profile: &str) {
    assert!(
        !Path::new(&join(support, "confined")).exists(),
        "the runtime copies stayed in {support}"
    );
    assert!(
        !Path::new(&join(support, "self-check.json")).exists(),
        "the self-check record stayed in {support}"
    );
    assert!(
        !confinement::profile_present(profile).unwrap(),
        "profile {profile} stayed"
    );
}

fn w5_assert_no_sid_ace(folder: &str, profile: &str) {
    let sid = confinement::derive_profile_sid(profile).unwrap().sid_string().unwrap();
    let out = Command::new("icacls").arg(folder).output().unwrap();
    let text = format!(
        "{}{}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
    assert!(
        !text.to_ascii_lowercase().contains(&sid.to_ascii_lowercase()),
        "the profile SID {sid} still has an entry on {folder}: {text}"
    );
}

#[test]
fn windows_transcription_only_install_and_setup_create_no_container_state() {
    let tmp = TempDir::new();
    let home = tmp.path("home");
    let local = join(&home, "AppData/Local");
    let temp = tmp.path("temp");
    let recordings = tmp.path("recordings");
    let tools = tmp.path("tools");
    let assistant = w5_compile_fixture(&tmp, "setup-assistant-stand-in.rs", "assistant/meeting-assistant.exe");
    let marker = tmp.path("assistant-marker.txt");
    for folder in [&home, &local, &temp, &recordings, &tools] {
        fs::create_dir_all(folder).unwrap();
    }
    let venv_python = tmp.path("venv/Scripts/python.exe");
    fs::create_dir_all(Path::new(&venv_python).parent().unwrap()).unwrap();
    fs::write(&venv_python, "fixture").unwrap();
    let profile = w5_profile("plain");
    let _guard = W5ProfileGuard(profile.clone());
    let support = join(&local, "MeetingMinutesRunner");
    let registry_before = registry_run_snapshot();
    let watchers_before = watcher_process_snapshot();

    let install = run_w5_install(
        &[
            "--transcription-only",
            "--no-autostart",
            "--recordings",
            &recordings,
            "--venv-python",
            &venv_python,
        ],
        &home,
        &local,
        &temp,
        &tools,
        &profile,
    );
    let text = output_text(&install);
    assert_eq!(install.status.code(), Some(0), "{text}");
    let config: serde_json::Value =
        serde_json::from_str(&fs::read_to_string(join(&support, "config.json")).unwrap()).unwrap();
    assert_eq!(config["generate"], serde_json::json!(false));
    w5_assert_container_absent(&support, &profile);
    assert!(Path::new(&join(&support, "bin/meeting-minutes-runner.exe")).is_file());
    assert!(Path::new(&join(&support, "meeting-report/SKILL.md")).is_file());

    let check = run_w5_setup(
        true,
        &assistant,
        &home,
        &local,
        &temp,
        &tools,
        &profile,
        &marker,
        &recordings,
        &home,
    );
    let check_text = output_text(&check);
    assert_eq!(check.status.code(), Some(2), "{check_text}");
    assert!(!check_text.contains("container:"), "{check_text}");
    assert!(!check_text.contains("claude:"), "{check_text}");
    let apply = run_w5_setup(
        false,
        &assistant,
        &home,
        &local,
        &temp,
        &tools,
        &profile,
        &marker,
        &recordings,
        &home,
    );
    let apply_text = output_text(&apply);
    assert_eq!(apply.status.code(), Some(2), "{apply_text}");
    assert!(!apply_text.contains("container:"), "{apply_text}");
    assert!(!apply_text.contains("claude:"), "{apply_text}");
    w5_assert_container_absent(&support, &profile);
    assert_eq!(registry_run_snapshot(), registry_before);
    assert_eq!(watcher_process_snapshot(), watchers_before);
}

#[test]
fn windows_opted_in_setup_provisions_reuses_checks_and_removes_everything() {
    let tmp = TempDir::new();
    let home = tmp.path("home");
    let local = join(&home, "AppData/Local");
    let temp = tmp.path("temp");
    let recordings = tmp.path("recordings");
    let tools = w5_tools(&tmp);
    let assistant = w5_compile_fixture(&tmp, "setup-assistant-stand-in.rs", "assistant/meeting-assistant.exe");
    let marker = tmp.path("assistant-marker.txt");
    for folder in [&home, &local, &temp, &recordings] {
        fs::create_dir_all(folder).unwrap();
    }
    let skill_venv = w5_fake_skill_venv(&tmp);
    let missing_claude = tmp.path("no-claude.exe");
    w5_config(&home, &recordings, &skill_venv, &missing_claude, true);
    let profile = w5_profile("lifecycle");
    let _guard = W5ProfileGuard(profile.clone());
    let support = join(&local, "MeetingMinutesRunner");
    let config_path = join(&support, "config.json");
    let registry_before = registry_run_snapshot();
    let watchers_before = watcher_process_snapshot();
    let before_check = tree_snapshot(&tmp.0);

    // --check is read-only and reports the lane and Claude readiness.
    let check = run_w5_setup(
        true,
        &assistant,
        &home,
        &local,
        &temp,
        &tools,
        &profile,
        &marker,
        &recordings,
        &home,
    );
    let check_text = output_text(&check);
    assert_eq!(check.status.code(), Some(2), "{check_text}");
    assert!(check_text.contains("missing container:"), "{check_text}");
    assert!(check_text.contains("missing claude:"), "{check_text}");
    assert_eq!(tree_snapshot(&tmp.0), before_check, "setup --check changed files");
    w5_assert_container_absent(&support, &profile);
    assert!(!Path::new(&marker).exists());

    // A found claude is reported with the login, Anthropic and budget notes.
    w5_config(&home, &recordings, &skill_venv, &assistant, true);
    let with_claude = tree_snapshot(&tmp.0);
    let claude_check = run_w5_setup(
        true,
        &assistant,
        &home,
        &local,
        &temp,
        &tools,
        &profile,
        &marker,
        &recordings,
        &home,
    );
    let claude_text = output_text(&claude_check);
    assert_eq!(claude_check.status.code(), Some(2), "{claude_text}");
    assert!(claude_text.contains("ready claude:"), "{claude_text}");
    assert!(claude_text.contains("login status is not checked"), "{claude_text}");
    assert!(
        claude_text.contains("transcript and screen frames to Anthropic"),
        "{claude_text}"
    );
    assert!(claude_text.contains("max_budget_usd"), "{claude_text}");
    assert_eq!(tree_snapshot(&tmp.0), with_claude, "check with claude changed files");

    // Apply provisions the container lane and reports every item ready. The debug-only
    // MMR_TEST_WATCHER_UNARMED seam keeps setup from writing the Run key or starting a watcher.
    let first = run_w5_setup(
        false,
        &assistant,
        &home,
        &local,
        &temp,
        &tools,
        &profile,
        &marker,
        &recordings,
        &home,
    );
    let first_text = output_text(&first);
    assert_eq!(first.status.code(), Some(0), "{first_text}");
    assert!(first_text.contains("ready container:"), "{first_text}");
    assert!(first_text.contains("ready claude:"), "{first_text}");
    assert!(
        first_text.contains("ready watcher: running; starts by itself at logon"),
        "{first_text}"
    );
    assert_eq!(fs::read_to_string(&marker).unwrap_or_default(), "install\n");
    let config_bytes = fs::read(&config_path).unwrap();
    assert_eq!(
        serde_json::from_slice::<serde_json::Value>(&config_bytes).unwrap()["generate"],
        serde_json::json!(true)
    );
    assert!(Path::new(&join(&support, "confined")).is_dir());
    let record_path = join(&support, "self-check.json");
    let record_bytes = fs::read(&record_path).expect("self-check record");
    let record: gate::SelfCheckRecord = serde_json::from_slice(&record_bytes).unwrap();
    assert!(record.passed);
    assert_eq!(record.runner_version, env!("CARGO_PKG_VERSION"));
    assert_eq!(record.windows_build, gate::current_windows_build().unwrap());
    assert!(confinement::profile_present(&profile).unwrap());
    assert_eq!(registry_run_snapshot(), registry_before, "setup wrote the Run key");
    assert_eq!(watcher_process_snapshot(), watchers_before, "setup started a watcher");

    // --check reports the ready lane and still changes nothing.
    let ready_tree = w5_tree(Path::new(&support));
    let ready_check = run_w5_setup(
        true,
        &assistant,
        &home,
        &local,
        &temp,
        &tools,
        &profile,
        &marker,
        &recordings,
        &home,
    );
    let ready_text = output_text(&ready_check);
    assert_eq!(ready_check.status.code(), Some(2), "{ready_text}");
    assert!(ready_text.contains("ready container:"), "{ready_text}");
    assert!(ready_text.contains("ready claude:"), "{ready_text}");
    assert!(
        ready_text.contains("missing watcher:") && ready_text.contains("not armed"),
        "{ready_text}"
    );
    assert_eq!(
        w5_tree(Path::new(&support)),
        ready_tree,
        "setup --check changed ready files"
    );
    assert!(confinement::profile_present(&profile).unwrap());

    // A second apply changes nothing that is ready.
    let first_tree = w5_tree(Path::new(&support));
    let installed_program = join(&support, "bin/meeting-minutes-runner.exe");
    let program_modified = fs::metadata(&installed_program).unwrap().modified().unwrap();
    let record_modified = fs::metadata(&record_path).unwrap().modified().unwrap();
    let manifest = Path::new(&join(&support, "confined"))
        .read_dir()
        .unwrap()
        .filter_map(|entry| entry.ok())
        .map(|entry| entry.path().join("manifest.json"))
        .find(|path| path.is_file())
        .unwrap();
    let manifest_modified = fs::metadata(&manifest).unwrap().modified().unwrap();
    let second = run_w5_setup(
        false,
        &assistant,
        &home,
        &local,
        &temp,
        &tools,
        &profile,
        &marker,
        &recordings,
        &home,
    );
    let second_text = output_text(&second);
    assert_eq!(second.status.code(), Some(0), "{second_text}");
    assert!(second_text.contains("ready container:"), "{second_text}");
    assert_eq!(
        fs::read_to_string(&marker).unwrap_or_default(),
        "install\n",
        "the recorder installer ran twice"
    );
    assert_eq!(fs::read(&config_path).unwrap(), config_bytes);
    assert_eq!(
        w5_tree(Path::new(&support)),
        first_tree,
        "the second apply changed ready files"
    );
    assert_eq!(
        fs::metadata(&installed_program).unwrap().modified().unwrap(),
        program_modified
    );
    assert_eq!(fs::metadata(&record_path).unwrap().modified().unwrap(), record_modified);
    assert_eq!(fs::metadata(&manifest).unwrap().modified().unwrap(), manifest_modified);
    assert_eq!(registry_run_snapshot(), registry_before);
    assert_eq!(watcher_process_snapshot(), watchers_before);

    // A failed self-check leaves the lane off and keeps the transcription-only installation.
    fs::remove_file(&record_path).unwrap();
    let userprofile_file = tmp.path("userprofile-file");
    fs::write(&userprofile_file, "not a folder").unwrap();
    let failed = run_w5_setup(
        false,
        &assistant,
        &home,
        &local,
        &temp,
        &tools,
        &profile,
        &marker,
        &recordings,
        &userprofile_file,
    );
    let failed_text = output_text(&failed);
    assert_eq!(failed.status.code(), Some(1), "{failed_text}");
    assert!(failed_text.contains("failed container:"), "{failed_text}");
    assert!(failed_text.to_ascii_lowercase().contains("self-check"), "{failed_text}");
    let failed_config: serde_json::Value = serde_json::from_str(&fs::read_to_string(&config_path).unwrap()).unwrap();
    assert_eq!(failed_config["generate"], serde_json::json!(false), "{failed_text}");
    w5_assert_container_absent(&support, &profile);
    assert!(Path::new(&installed_program).is_file());
    assert!(Path::new(&join(&support, "meeting-report/SKILL.md")).is_file());
    assert_eq!(registry_run_snapshot(), registry_before);
    assert_eq!(watcher_process_snapshot(), watchers_before);

    // Opt back in through install --self-name, then opt out through --transcription-only.
    let claude = w5_compile_fixture(&tmp, "media-stand-in.rs", "claude-stand-in.exe");
    let opt_in = run_w5_install(
        &["--self-name", "Ada", "--claude", &claude, "--no-autostart"],
        &home,
        &local,
        &temp,
        &tools,
        &profile,
    );
    let opt_in_text = output_text(&opt_in);
    assert_eq!(opt_in.status.code(), Some(0), "{opt_in_text}");
    let opted_config: serde_json::Value = serde_json::from_str(&fs::read_to_string(&config_path).unwrap()).unwrap();
    assert_eq!(opted_config["generate"], serde_json::json!(true));
    assert!(confinement::profile_present(&profile).unwrap());
    assert!(Path::new(&join(&support, "self-check.json")).is_file());
    let skill_dir = join(&support, "meeting-report");
    let opted_out = run_w5_install(
        &["--transcription-only", "--no-autostart"],
        &home,
        &local,
        &temp,
        &tools,
        &profile,
    );
    let opted_out_text = output_text(&opted_out);
    assert_eq!(opted_out.status.code(), Some(0), "{opted_out_text}");
    let off_config: serde_json::Value = serde_json::from_str(&fs::read_to_string(&config_path).unwrap()).unwrap();
    assert_eq!(off_config["generate"], serde_json::json!(false));
    w5_assert_container_absent(&support, &profile);
    w5_assert_no_sid_ace(&skill_dir, &profile);
    assert!(Path::new(&skill_dir).is_dir());
    assert!(Path::new(&installed_program).is_file());

    // Opt in again, then uninstall removes the container state along with the programs and skill.
    let again = run_w5_install(
        &["--self-name", "Ada", "--claude", &claude, "--no-autostart"],
        &home,
        &local,
        &temp,
        &tools,
        &profile,
    );
    let again_text = output_text(&again);
    assert_eq!(again.status.code(), Some(0), "{again_text}");
    assert!(confinement::profile_present(&profile).unwrap());
    let uninstall = w5_uninstall(&home, &local, &temp, &tools, &profile);
    let uninstall_text = output_text(&uninstall);
    assert_eq!(uninstall.status.code(), Some(0), "{uninstall_text}");
    w5_assert_container_absent(&support, &profile);
    assert!(!Path::new(&installed_program).exists());
    assert!(!Path::new(&skill_dir).exists());
    assert_eq!(registry_run_snapshot(), registry_before);
    assert_eq!(watcher_process_snapshot(), watchers_before);
}

#[test]
fn windows_install_self_name_failure_leaves_transcription_only_installed() {
    let tmp = TempDir::new();
    let home = tmp.path("home");
    let local = join(&home, "AppData/Local");
    let temp = tmp.path("temp");
    let recordings = tmp.path("recordings");
    let tools = w5_tools(&tmp);
    for folder in [&home, &local, &temp, &recordings] {
        fs::create_dir_all(folder).unwrap();
    }
    let skill_venv = w5_fake_skill_venv(&tmp);
    let claude = w5_compile_fixture(&tmp, "media-stand-in.rs", "claude-stand-in.exe");
    w5_config(&home, &recordings, &skill_venv, &claude, false);
    let initial_path = join(&local, "MeetingMinutesRunner/config.json");
    let mut initial: serde_json::Value = serde_json::from_str(&fs::read_to_string(&initial_path).unwrap()).unwrap();
    initial["self_name"] = serde_json::json!("Old Name");
    initial["claude"] = serde_json::json!(tmp.path("old-claude.exe"));
    fs::write(&initial_path, serde_json::to_string_pretty(&initial).unwrap()).unwrap();
    let profile = w5_profile("install-fail");
    let _guard = W5ProfileGuard(profile.clone());
    let support = join(&local, "MeetingMinutesRunner");
    let config_path = join(&support, "config.json");
    let registry_before = registry_run_snapshot();
    let watchers_before = watcher_process_snapshot();
    let userprofile_file = tmp.path("userprofile-file");
    fs::write(&userprofile_file, "not a folder").unwrap();

    let output = Command::new(env!("CARGO_BIN_EXE_meeting-minutes-runner"))
        .args([
            "install",
            "--self-name",
            "New Name",
            "--claude",
            &claude,
            "--no-autostart",
        ])
        .current_dir(&home)
        .env("USERPROFILE", &userprofile_file)
        .env("HOME", &home)
        .env("LOCALAPPDATA", &local)
        .env("TEMP", &temp)
        .env("TMP", &temp)
        .env("PATH", &tools)
        .env("MMR_TEST_PROFILE", &profile)
        .env("MMR_TEST_WATCHER_UNARMED", "1")
        .output()
        .unwrap();
    let text = output_text(&output);
    assert_eq!(output.status.code(), Some(1), "{text}");
    assert!(text.to_ascii_lowercase().contains("minutes were left off"), "{text}");
    let config: serde_json::Value = serde_json::from_str(&fs::read_to_string(&config_path).unwrap()).unwrap();
    assert_eq!(config["generate"], serde_json::json!(false), "{text}");
    assert_eq!(config["self_name"], serde_json::json!("New Name"), "{text}");
    assert_eq!(config["claude"], serde_json::json!(claude), "{text}");
    w5_assert_container_absent(&support, &profile);
    assert!(Path::new(&join(&support, "bin/meeting-minutes-runner.exe")).is_file());
    assert!(Path::new(&join(&support, "meeting-report/SKILL.md")).is_file());
    assert_eq!(registry_run_snapshot(), registry_before);
    assert_eq!(watcher_process_snapshot(), watchers_before);
}

#[test]
fn windows_setup_check_recognizes_inline_and_dotted_processing_replacements() {
    let tmp = TempDir::new();
    let home = tmp.path("home");
    let local = join(&home, "AppData/Local");
    let temp = tmp.path("temp");
    let recordings = tmp.path("recordings");
    let tools = tmp.path("tools");
    let assistant = w5_compile_fixture(&tmp, "media-stand-in.rs", "assistant/meeting-assistant.exe");
    let marker = tmp.path("assistant-marker.txt");
    for folder in [&home, &local, &temp, &recordings, &tools] {
        fs::create_dir_all(folder).unwrap();
    }
    let skill_venv = w5_fake_skill_venv(&tmp);
    let support = join(&local, "MeetingMinutesRunner");
    skill::install(&join(&support, "meeting-report")).unwrap();
    w5_config(&home, &recordings, &skill_venv, &tmp.path("no-claude.exe"), false);
    let processing = join(&support, "processing.toml");
    let profile = w5_profile("inline");
    let _guard = W5ProfileGuard(profile.clone());

    for form in [
        "transcribe = { script = \"./replacement.py\" }\n",
        "\"transcribe\".script = \"./replacement.py\"\n",
    ] {
        fs::write(&processing, form).unwrap();
        let check = run_w5_setup(
            true,
            &assistant,
            &home,
            &local,
            &temp,
            &tools,
            &profile,
            &marker,
            &recordings,
            &home,
        );
        let text = output_text(&check);
        assert_eq!(check.status.code(), Some(2), "{form}: {text}");
        assert!(text.contains("missing container:"), "{form}: {text}");
    }
    fs::remove_dir_all(join(&support, "meeting-report")).unwrap();
    fs::write(&processing, "transcribe = { script = \"./replacement.py\" }\n").unwrap();
    let check = run_w5_setup(
        true,
        &assistant,
        &home,
        &local,
        &temp,
        &tools,
        &profile,
        &marker,
        &recordings,
        &home,
    );
    let text = output_text(&check);
    assert_eq!(check.status.code(), Some(2), "{text}");
    assert!(text.contains("missing container:"), "{text}");
    assert!(text.contains("could not be checked"), "{text}");
}

#[test]
fn windows_run_reruns_the_offline_self_check_when_the_record_is_missing_or_stale() {
    let tmp = TempDir::new();
    let recordings = tmp.path("recordings");
    fs::create_dir_all(&recordings).unwrap();
    let home = tmp.path("home");
    let local = join(&home, "AppData/Local");
    let temp = tmp.path("temp");
    for folder in [&home, &local, &temp] {
        fs::create_dir_all(folder).unwrap();
    }
    let support = join(&local, "MeetingMinutesRunner");
    skill::install(&join(&support, "meeting-report")).unwrap();
    let test = TestProfile::new("w5-recheck");
    let config = w3_test_config(&tmp, &recordings, true);
    let config_path = w3_write_config(&tmp, &config, "");
    let _runtime = w3_dummy_runtime(&support);
    let record_path = gate::record_path(&support);
    let failure_path = gate::failure_path(&support);
    let log_path = join(&config.log_dir, "runner.log");
    let run_with = |config_file: &str, userprofile: &str, verbose: bool| {
        let mut command = Command::new(env!("CARGO_BIN_EXE_meeting-minutes-runner"));
        command.arg("run");
        if verbose {
            command.arg("-v");
        }
        command
            .args(["--config", config_file])
            .current_dir(&home)
            .env("USERPROFILE", userprofile)
            .env("HOME", &home)
            .env("LOCALAPPDATA", &local)
            .env("TEMP", &temp)
            .env("TMP", &temp)
            .env("MMR_TEST_PROFILE", test.profile.name())
            .env("MMR_TEST_WATCHER_UNARMED", "1")
            .output()
            .unwrap()
    };
    let run = |userprofile: &str| run_with(&config_path, userprofile, false);
    let status = |config_file: &str| {
        Command::new(env!("CARGO_BIN_EXE_meeting-minutes-runner"))
            .args(["status", "--config", config_file])
            .current_dir(&home)
            .env("USERPROFILE", &home)
            .env("HOME", &home)
            .env("LOCALAPPDATA", &local)
            .env("TEMP", &temp)
            .env("TMP", &temp)
            .env("MMR_TEST_PROFILE", test.profile.name())
            .env("MMR_TEST_WATCHER_UNARMED", "1")
            .output()
            .unwrap()
    };

    // Missing record: rerun, write a passing record, continue.
    let output = run(&home);
    let text = output_text(&output);
    assert_eq!(output.status.code(), Some(0), "{text}");
    let record: gate::SelfCheckRecord = serde_json::from_str(&fs::read_to_string(&record_path).unwrap()).unwrap();
    assert_eq!(record, gate::SelfCheckRecord::current_pass().unwrap());

    // Stale runner version or Windows build: rerun, rewrite the passing record, continue.
    for stale in [
        gate::SelfCheckRecord {
            passed: true,
            runner_version: "0.0.0-old".into(),
            windows_build: gate::current_windows_build().unwrap(),
        },
        gate::SelfCheckRecord {
            passed: true,
            runner_version: env!("CARGO_PKG_VERSION").into(),
            windows_build: "10.0.1".into(),
        },
    ] {
        gate::write_record(&support, &stale).unwrap();
        let output = run(&home);
        let text = output_text(&output);
        assert_eq!(output.status.code(), Some(0), "{text}");
        let record: gate::SelfCheckRecord = serde_json::from_str(&fs::read_to_string(&record_path).unwrap()).unwrap();
        assert_eq!(record, gate::SelfCheckRecord::current_pass().unwrap());
    }

    // A failed rerun leaves minutes off, records the failure, and exits 0 so bundled
    // transcription can continue; the next runs do not rerun the check.
    fs::remove_file(&record_path).unwrap();
    let userprofile_file = tmp.path("userprofile-file");
    fs::write(&userprofile_file, "not a folder").unwrap();
    let output = run(&userprofile_file);
    let text = output_text(&output);
    assert_eq!(output.status.code(), Some(0), "{text}");
    let failed: gate::SelfCheckRecord = serde_json::from_str(&fs::read_to_string(&record_path).unwrap()).unwrap();
    assert!(!failed.passed);
    assert_eq!(failed.runner_version, env!("CARGO_PKG_VERSION"));
    assert_eq!(failed.windows_build, gate::current_windows_build().unwrap());
    let failure_text = fs::read_to_string(&failure_path).unwrap();
    assert!(failure_text.contains("self-check"), "{failure_text}");
    let log = fs::read_to_string(&log_path).unwrap();
    assert!(log.contains("minutes are off:"), "{log}");
    assert!(log.contains("self-check"), "{log}");
    let status_output = status(&config_path);
    let status_text = output_text(&status_output);
    assert_eq!(status_output.status.code(), Some(0), "{status_text}");
    assert!(status_text.contains("minutes off:"), "{status_text}");
    assert!(status_text.contains("self-check"), "{status_text}");

    let record_modified = fs::metadata(&record_path).unwrap().modified().unwrap();
    let failure_modified = fs::metadata(&failure_path).unwrap().modified().unwrap();
    std::thread::sleep(Duration::from_millis(30));
    let output = run(&userprofile_file);
    assert_eq!(output.status.code(), Some(0), "{}", output_text(&output));
    assert_eq!(
        fs::metadata(&record_path).unwrap().modified().unwrap(),
        record_modified,
        "the failed record was rewritten by a second run"
    );
    assert_eq!(
        fs::metadata(&failure_path).unwrap().modified().unwrap(),
        failure_modified
    );
    // Even with a working home folder, the current failure blocks another check until it changes.
    let output = run(&home);
    assert_eq!(output.status.code(), Some(0), "{}", output_text(&output));
    assert_eq!(
        fs::metadata(&record_path).unwrap().modified().unwrap(),
        record_modified,
        "a current failure record did not stop the rerun"
    );
    assert!(
        !serde_json::from_str::<gate::SelfCheckRecord>(&fs::read_to_string(&record_path).unwrap())
            .unwrap()
            .passed
    );

    // A different runner version invalidates the recorded failure and reruns the check.
    gate::write_record(
        &support,
        &gate::SelfCheckRecord {
            passed: false,
            runner_version: "0.0.0-old".into(),
            windows_build: gate::current_windows_build().unwrap(),
        },
    )
    .unwrap();
    let output = run(&home);
    assert_eq!(output.status.code(), Some(0), "{}", output_text(&output));
    let passed: gate::SelfCheckRecord = serde_json::from_str(&fs::read_to_string(&record_path).unwrap()).unwrap();
    assert_eq!(passed, gate::SelfCheckRecord::current_pass().unwrap());
    assert!(fs::symlink_metadata(&failure_path).is_err());

    // A different Windows build invalidates a recorded failure too.
    fs::remove_file(&record_path).unwrap();
    assert_eq!(
        run(&userprofile_file).status.code(),
        Some(0),
        "failed minutes rerun should still exit 0"
    );
    gate::write_record(
        &support,
        &gate::SelfCheckRecord {
            passed: false,
            runner_version: env!("CARGO_PKG_VERSION").into(),
            windows_build: "10.0.1".into(),
        },
    )
    .unwrap();
    let output = run(&home);
    assert_eq!(output.status.code(), Some(0), "{}", output_text(&output));
    let passed: gate::SelfCheckRecord = serde_json::from_str(&fs::read_to_string(&record_path).unwrap()).unwrap();
    assert_eq!(passed, gate::SelfCheckRecord::current_pass().unwrap());

    // A configured replacement is refused instead of falling back, its failure is recorded,
    // and later runs neither rerun the check nor touch state or a job.
    let script = tmp.path("config/replacement.py");
    fs::write(&script, "print('x')\n").unwrap();
    let processing = format!("[transcribe]\nscript = {}\n", serde_json::to_string(&script).unwrap());
    let script_config = w3_test_config(&tmp, &recordings, false);
    let script_config_path = w3_write_config(&tmp, &script_config, &processing);
    fs::remove_file(&record_path).unwrap();
    let output = run_with(&script_config_path, &userprofile_file, false);
    let text = output_text(&output);
    assert_eq!(output.status.code(), Some(1), "{text}");
    assert!(text.contains("transcribe.script:"), "{text}");
    assert!(text.contains("the offline self-check pass record is missing"), "{text}");
    let failed: gate::SelfCheckRecord = serde_json::from_str(&fs::read_to_string(&record_path).unwrap()).unwrap();
    assert!(!failed.passed);
    assert!(fs::symlink_metadata(&failure_path).is_ok());
    let log = fs::read_to_string(&log_path).unwrap();
    assert!(log.contains("replacements are off:"), "{log}");
    let status_output = status(&script_config_path);
    let status_text = output_text(&status_output);
    assert_eq!(status_output.status.code(), Some(0), "{status_text}");
    assert!(status_text.contains("replacements off:"), "{status_text}");
    assert!(!status_text.contains("minutes off:"), "{status_text}");
    assert!(fs::symlink_metadata(&script_config.state_file).is_err());
    assert!(fs::symlink_metadata(join(&script_config.jobs_dir, ".processing-v1")).is_err());

    let record_modified = fs::metadata(&record_path).unwrap().modified().unwrap();
    std::thread::sleep(Duration::from_millis(30));
    let output = run_with(&script_config_path, &userprofile_file, false);
    let text = output_text(&output);
    assert_eq!(output.status.code(), Some(1), "{text}");
    assert!(text.contains("transcribe.script:"), "{text}");
    assert_eq!(
        fs::metadata(&record_path).unwrap().modified().unwrap(),
        record_modified,
        "the replacement refusal reran the check"
    );
}

#[test]
fn windows_install_autostart_with_test_seam_never_writes_the_run_key_or_starts_a_watcher() {
    let tmp = TempDir::new();
    let home = tmp.path("home");
    let local = join(&home, "AppData/Local");
    let temp = tmp.path("temp");
    let recordings = tmp.path("recordings");
    let tools = tmp.path("tools");
    for folder in [&home, &local, &temp, &recordings, &tools] {
        fs::create_dir_all(folder).unwrap();
    }
    let venv_python = tmp.path("venv/Scripts/python.exe");
    fs::create_dir_all(Path::new(&venv_python).parent().unwrap()).unwrap();
    fs::write(&venv_python, "fixture").unwrap();
    let profile = w5_profile("install-arm");
    let _guard = W5ProfileGuard(profile.clone());
    let registry_before = registry_run_snapshot();
    let watchers_before = watcher_process_snapshot();
    let output = Command::new(env!("CARGO_BIN_EXE_meeting-minutes-runner"))
        .args([
            "install",
            "--transcription-only",
            "--recordings",
            &recordings,
            "--venv-python",
            &venv_python,
        ])
        .current_dir(&home)
        .env("USERPROFILE", &home)
        .env("HOME", &home)
        .env("LOCALAPPDATA", &local)
        .env("TEMP", &temp)
        .env("TMP", &temp)
        .env("PATH", &tools)
        .env("MMR_TEST_PROFILE", &profile)
        .env("MMR_TEST_WATCHER_UNARMED", "1")
        .output()
        .unwrap();
    let text = output_text(&output);
    assert_eq!(output.status.code(), Some(0), "{text}");
    assert!(
        text.contains("transcribed by themselves from now on and at every logon"),
        "{text}"
    );
    assert_eq!(registry_run_snapshot(), registry_before, "install wrote the Run key");
    assert_eq!(watcher_process_snapshot(), watchers_before, "install started a watcher");
}

#[cfg(debug_assertions)]
#[test]
fn production_profile_operations_fail_loudly_in_debug_builds_without_the_test_seam() {
    for result in [
        confinement::create_profile(confinement::PRODUCTION_PROFILE_NAME).map(|_| ()),
        confinement::delete_profile(confinement::PRODUCTION_PROFILE_NAME),
        confinement::derive_profile_sid(confinement::PRODUCTION_PROFILE_NAME).map(|_| ()),
        confinement::existing_profile(confinement::PRODUCTION_PROFILE_NAME).map(|_| ()),
        confinement::profile_present(confinement::PRODUCTION_PROFILE_NAME).map(|_| ()),
    ] {
        let error = result.expect_err("a production profile operation unexpectedly succeeded");
        assert!(error.to_string().contains("production AppContainer profile"), "{error}");
    }
}

#[test]
fn windows_child_environment_sets_no_default_current_directory_in_exe_path() {
    let mut command = Command::new("placeholder.exe");
    platform::windows::child_environment(&mut command, "");
    let value = command
        .get_envs()
        .find(|(key, _)| *key == std::ffi::OsStr::new("NoDefaultCurrentDirectoryInExePath"))
        .and_then(|(_, value)| value)
        .map(|value| value.to_string_lossy().into_owned());
    assert_eq!(value.as_deref(), Some("1"));
}

#[test]
fn stage2_broker_ends_when_the_generator_gains_an_executable_or_script() {
    for (name, tag) in [("git.cmd", "w4-ext-cmd"), ("rg.exe", "w4-ext-exe")] {
        let fixture = BrokerFixture::new(tag);
        let args = fixture.write_html_inputs();
        fs::write(join(&fixture.generator, name), b"not a real program\n").unwrap();
        let call = serde_json::json!({
            "jsonrpc": "2.0", "id": 1, "method": "tools/call",
            "params": {"name": "run_script", "arguments": {"script": "build_html.py", "args": args}}
        });
        let input = format!(
            "{}{}",
            request_line(call),
            request_line(serde_json::json!({"jsonrpc": "2.0", "id": 2, "method": "ping"}))
        );
        let (status, responses, stderr) = run_broker(&fixture.context, &input);
        assert_eq!(status.and_then(|status| status.code()), Some(1), "{name}: {stderr}");
        assert_eq!(responses.len(), 1, "{name}: {responses:?}");
        assert_eq!(responses[0]["id"], 1);
        assert_eq!(responses[0]["result"]["isError"], true, "{name}: {}", responses[0]);
        let text = responses[0]["result"]["content"][0]["text"].as_str().unwrap();
        let lower = text.to_ascii_lowercase();
        assert!(
            lower.contains(&name.to_ascii_lowercase()) || lower.contains("executable") || lower.contains("script"),
            "{name}: {text}"
        );
    }
}

// --- Windows Recycle Bin and files-stage network capability ---

fn recycle_bin_item_count(path: &Path) -> i64 {
    use std::os::windows::ffi::OsStrExt;
    use windows_sys::Win32::Storage::FileSystem::GetVolumePathNameW;
    use windows_sys::Win32::UI::Shell::{SHQUERYRBINFO, SHQueryRecycleBinW};
    let full: Vec<u16> = path.as_os_str().encode_wide().chain(std::iter::once(0)).collect();
    let mut root = vec![0u16; 1024];
    // SAFETY: both pointers are valid for the call and the buffer holds `root.len()` UTF-16 units.
    let ok = unsafe { GetVolumePathNameW(full.as_ptr(), root.as_mut_ptr(), root.len() as u32) };
    assert_ne!(ok, 0, "GetVolumePathNameW failed for {}", path.display());
    let mut info: SHQUERYRBINFO = unsafe { std::mem::zeroed() };
    info.cbSize = std::mem::size_of::<SHQUERYRBINFO>() as u32;
    // SAFETY: `root` is NUL-terminated and `info` has its size set.
    let hr = unsafe { SHQueryRecycleBinW(root.as_ptr(), &mut info) };
    assert!(hr >= 0, "SHQueryRecycleBinW failed: 0x{:08x}", hr as u32);
    info.i64NumItems
}

#[test]
fn trash_refuses_a_mismatched_sha256_and_a_changed_mtime() {
    let tmp = TempDir::new();
    let folder = tmp.path("fresh");
    fs::create_dir_all(&folder).unwrap();
    let filename = format!(
        "mmr-trash-refusal-{}-{}.bin",
        std::process::id(),
        COUNTER.fetch_add(1, Ordering::Relaxed)
    );
    let path = join(&folder, &filename);
    let bytes = b"temporary recording for refusal checks";
    fs::write(&path, bytes).unwrap();
    let metadata = fs::metadata(&path).unwrap();
    let size = metadata.len();
    let mtime = platform::mtime(&metadata);
    let digest = sha256_hex(bytes);
    let wrong = sha256_hex(b"different bytes");

    let refused = platform::trash_recording(&folder, &filename, size, mtime, &digest, &wrong);
    assert!(
        matches!(refused, platform::TrashResult::Refused(ref reason) if reason.contains("SHA-256")),
        "{refused:?}"
    );
    assert_eq!(fs::read(&path).unwrap(), bytes);

    let refused = platform::trash_recording(&folder, &filename, size, mtime + 10.0, &digest, &digest);
    assert!(
        matches!(refused, platform::TrashResult::Refused(ref reason) if reason.contains("modification time")),
        "{refused:?}"
    );
    assert_eq!(fs::read(&path).unwrap(), bytes);
}

#[test]
#[ignore = "moves a temporary file to the current user's Recycle Bin"]
fn windows_trash_moves_a_temporary_file_to_the_recycle_bin() {
    let tmp = TempDir::new();
    let folder = tmp.path("fresh");
    fs::create_dir_all(&folder).unwrap();
    let filename = format!(
        "mmr-trash-move-{}-{}.bin",
        std::process::id(),
        COUNTER.fetch_add(1, Ordering::Relaxed)
    );
    let path = join(&folder, &filename);
    let bytes = b"temporary recording moved to the Recycle Bin by a test";
    fs::write(&path, bytes).unwrap();
    let metadata = fs::metadata(&path).unwrap();
    let size = metadata.len();
    let mtime = platform::mtime(&metadata);
    let digest = sha256_hex(bytes);
    let before = recycle_bin_item_count(Path::new(&folder));
    let result = platform::trash_recording(&folder, &filename, size, mtime, &digest, &digest);
    assert_eq!(result, platform::TrashResult::Trashed);
    assert!(
        fs::symlink_metadata(&path).is_err(),
        "the recording is still in its folder"
    );
    let after = recycle_bin_item_count(Path::new(&folder));
    assert!(
        after > before,
        "the Recycle Bin count did not grow: {before} -> {after}"
    );
}

#[test]
#[ignore = "needs network"]
fn confined_python_reaches_the_network_only_with_the_internet_client_capability() {
    let tmp = TempDir::new();
    let test = TestProfile::new("net-capability");
    let support = join(&tmp.path("local"), "MeetingMinutesRunner");
    fs::create_dir_all(&support).unwrap();
    let layout = w3_small_python_runtime(&tmp, &support);
    runtime::grant_read(&layout, test.profile.sid()).unwrap();
    let work = tmp.path("work");
    fs::create_dir_all(&work).unwrap();
    confinement::add_grant(Path::new(&work), test.profile.sid(), GrantAccess::ReadExecute).unwrap();
    let script = "import socket\nsocket.create_connection(('example.com', 443), 10).close()\nprint('connected')\n";
    let command = ConfinedCommand {
        program: PathBuf::from(&layout.venv_python),
        arguments: vec![os("-B"), os("-E"), os("-s"), os("-X"), os("utf8"), os("-c"), os(script)],
        working_directory: PathBuf::from(&work),
        environment: vec![],
    };
    let offline = confinement::run_confined(&test.profile, &command, &[], Duration::from_secs(30), &|| false)
        .unwrap()
        .expect("the offline check finishes");
    assert_ne!(
        offline.code,
        0,
        "offline python reached the network: {}",
        output_of(&offline)
    );
    let online = confinement::run_confined_with_capabilities(
        &test.profile,
        &command,
        &[],
        Duration::from_secs(30),
        &|| false,
        confinement::Capabilities::InternetClient,
    )
    .unwrap()
    .expect("the online check finishes");
    assert_eq!(online.code, 0, "online python failed: {}", output_of(&online));
    assert!(
        String::from_utf8_lossy(&online.stdout).contains("connected"),
        "{}",
        output_of(&online)
    );
}
