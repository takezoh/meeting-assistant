#![cfg(unix)]

//! The real system's handling of files and processes that stage 2 could have tampered with.

use std::fs;
use std::io::{BufRead, BufReader};
use std::os::unix::fs::{PermissionsExt, symlink};
use std::path::PathBuf;
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicU32, Ordering};
use std::thread;
use std::time::{Duration, Instant};

use meeting_minutes_runner::config::Config;
#[cfg(target_os = "macos")]
use meeting_minutes_runner::platform::unix::launchagent;
use meeting_minutes_runner::platform::unix::{end_group, group_leftovers, in_own_session};
use meeting_minutes_runner::runner::System;
use meeting_minutes_runner::skill;
use meeting_minutes_runner::stages::{self, join};
use meeting_minutes_runner::system::HostSystem;

const REC: &str = "2026-11-26_10-00-00_GoogleMeet.mp4";

static COUNTER: AtomicU32 = AtomicU32::new(0);

struct TempDir(PathBuf);

impl TempDir {
    fn new() -> TempDir {
        let n = COUNTER.fetch_add(1, Ordering::Relaxed);
        let path = std::env::temp_dir().join(format!("minutes-runner-test-{}-{n}", std::process::id()));
        fs::create_dir_all(&path).unwrap();
        TempDir(fs::canonicalize(path).unwrap())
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

struct Setup {
    tmp: TempDir,
    system: HostSystem,
    recordings: String,
    job: String,
    secret: String,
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
        "/usr/bin/true".into(),
        "/usr/bin/python3".into(),
    );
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
    let secret = tmp.path("secret.txt");
    fs::write(&secret, "secret").unwrap();
    Setup {
        tmp,
        system,
        recordings,
        job,
        secret,
    }
}

#[test]
fn logs_are_kept_outside_the_job_folder() {
    let s = setup();
    let logs = PathBuf::from(s.system.logs(REC).unwrap());
    let job = PathBuf::from(&s.job);
    assert!(logs.starts_with(&s.tmp.0), "{}", logs.display());
    assert!(!logs.starts_with(&job), "{}", logs.display());
}

#[test]
fn cleaning_up_removes_the_copy_and_the_audio_only() {
    let s = setup();
    fs::write(join(&s.job, REC), "copy of the recording").unwrap();
    for name in ["me.wav", "asr_me.json", stages::REPORT] {
        fs::write(join(&s.job, name), "x").unwrap();
    }
    s.system.clean_up(REC).unwrap();
    let mut left: Vec<String> = fs::read_dir(&s.job)
        .unwrap()
        .map(|e| e.unwrap().file_name().into_string().unwrap())
        .collect();
    left.sort();
    assert_eq!(left, ["asr_me.json", "report.html"]);
    assert_eq!(fs::read(join(&s.recordings, REC)).unwrap(), b"original recording");
}

#[test]
fn discarding_a_job_removes_its_folder_without_following_links_in_it() {
    let s = setup();
    fs::write(join(&s.job, REC), "copy of the recording").unwrap();
    fs::create_dir_all(join(&s.job, "minutes")).unwrap();
    fs::write(join(&s.job, "minutes/frame.jpg"), "x").unwrap();
    symlink(&s.secret, join(&s.job, "me.wav")).unwrap();
    symlink(&s.recordings, join(&s.job, "linked-recordings")).unwrap();
    s.system.discard_job(REC).unwrap();
    assert!(fs::symlink_metadata(&s.job).is_err());
    assert_eq!(fs::read_to_string(&s.secret).unwrap(), "secret");
    assert_eq!(fs::read(join(&s.recordings, REC)).unwrap(), b"original recording");
    // A job that is not there is already discarded.
    s.system.discard_job(REC).unwrap();
}

#[test]
fn discarding_a_job_that_is_a_link_removes_the_link_only() {
    let s = setup();
    let elsewhere = s.tmp.path("elsewhere");
    fs::create_dir_all(&elsewhere).unwrap();
    fs::write(join(&elsewhere, "kept.txt"), "kept").unwrap();
    fs::remove_dir_all(&s.job).unwrap();
    symlink(&elsewhere, &s.job).unwrap();
    s.system.discard_job(REC).unwrap();
    assert!(fs::symlink_metadata(&s.job).is_err());
    assert_eq!(fs::read_to_string(join(&elsewhere, "kept.txt")).unwrap(), "kept");
}

#[test]
fn the_state_survives_a_round_trip_through_its_file() {
    let s = setup();
    assert!(s.system.load_state().unwrap().is_empty());
    let (size, mtime) = s.system.stat(REC).unwrap();
    let mut entries = meeting_minutes_runner::state::Entries::new();
    entries.insert(
        REC.into(),
        meeting_minutes_runner::state::Entry::new(
            meeting_minutes_runner::state::Status::Transcribe,
            size,
            mtime,
            serde_json::json!({}),
        ),
    );
    s.system.save_state(&entries).unwrap();
    let loaded = s.system.load_state().unwrap();
    assert_eq!(loaded, entries);
    assert_eq!(s.system.stat(REC).unwrap(), (loaded[REC].size, loaded[REC].mtime));
}

#[test]
fn members_of_a_finished_leaders_group_are_found() {
    let rows = [(1, 1), (500, 500), (501, 500), (502, 500), (600, 600)];
    assert_eq!(
        group_leftovers(&rows, 500),
        Vec::<i32>::new(),
        "the leader still exists: nothing is guessed"
    );
    assert_eq!(group_leftovers(&[(501, 500), (502, 500), (600, 600)], 500), [501, 502]);
}

#[test]
fn a_reused_leader_id_is_left_alone() {
    assert_eq!(group_leftovers(&[(500, 700), (501, 500)], 500), Vec::<i32>::new());
}

fn alive(pid: i32) -> bool {
    // SAFETY: signal 0 only checks that the process exists.
    unsafe { libc::kill(pid, 0) == 0 }
}

#[test]
fn a_background_command_outliving_its_leader_is_killed() {
    let mut command = Command::new("/bin/sh");
    command
        .args(["-c", "sleep 30 & echo $!"])
        .stdout(Stdio::piped())
        .stdin(Stdio::null());
    in_own_session(&mut command);
    let mut leader = command.spawn().unwrap();
    let mut line = String::new();
    BufReader::new(leader.stdout.take().unwrap())
        .read_line(&mut line)
        .unwrap();
    let child: i32 = line.trim().parse().unwrap();
    leader.wait().unwrap();
    assert!(alive(child), "the background command still runs");
    end_group(leader.id());
    let deadline = Instant::now() + Duration::from_secs(5);
    while alive(child) && Instant::now() < deadline {
        thread::sleep(Duration::from_millis(100));
    }
    assert!(!alive(child));
}

#[test]
fn the_skill_is_installed_whole_and_checked_file_by_file() {
    let tmp = TempDir::new();
    let dir = tmp.path("share/meeting-report");
    assert!(skill::check(&dir).is_err());
    skill::install(&dir).unwrap();
    skill::check(&dir).unwrap();
    for file in skill::FILES {
        let mode = fs::metadata(join(&dir, file.path)).unwrap().permissions().mode();
        assert_eq!(mode & 0o111 != 0, file.executable, "{}", file.path);
    }
    // Python's caches beside the scripts are not part of the skill.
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
}

#[test]
fn a_link_in_the_skill_is_refused_and_a_link_in_its_place_is_replaced() {
    let tmp = TempDir::new();
    let dir = tmp.path("meeting-report");
    skill::install(&dir).unwrap();
    let elsewhere = tmp.path("elsewhere.md");
    fs::copy(join(&dir, "SKILL.md"), &elsewhere).unwrap();
    fs::remove_file(join(&dir, "SKILL.md")).unwrap();
    symlink(&elsewhere, join(&dir, "SKILL.md")).unwrap();
    assert!(skill::check(&dir).is_err());

    let other = tmp.path("other");
    fs::create_dir_all(&other).unwrap();
    fs::write(join(&other, "kept"), b"kept").unwrap();
    skill::remove(&dir).unwrap();
    symlink(&other, &dir).unwrap();
    skill::install(&dir).unwrap();
    assert!(fs::symlink_metadata(&dir).unwrap().is_dir());
    skill::check(&dir).unwrap();
    assert_eq!(fs::read(join(&other, "kept")).unwrap(), b"kept");
}

#[cfg(target_os = "macos")]
#[test]
fn launchd_accepts_the_property_list() {
    let tmp = TempDir::new();
    let file = tmp.path("agent.plist");
    let program = ["/x y/meeting-minutes-runner".to_string(), "run".to_string()];
    fs::write(
        &file,
        launchagent::property_list(&program, "/rec & co", "/logs", "/bin"),
    )
    .unwrap();
    let lint = Command::new("/usr/bin/plutil").args(["-lint", &file]).output().unwrap();
    assert!(lint.status.success(), "{}", String::from_utf8_lossy(&lint.stdout));
    let extract = |key: &str| {
        let out = Command::new("/usr/bin/plutil")
            .args(["-extract", key, "raw", "-o", "-", &file])
            .output()
            .unwrap();
        String::from_utf8(out.stdout).unwrap().trim().to_string()
    };
    assert_eq!(extract("ProgramArguments.0"), "/x y/meeting-minutes-runner");
    assert_eq!(extract("WatchPaths.0"), "/rec & co");
    assert_eq!(extract("StartInterval"), "600");
    assert_eq!(extract("RunAtLoad"), "true");
}
