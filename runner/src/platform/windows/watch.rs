//! The Windows watcher loop: start the installed runner repeatedly, with a lock of its own and a named event
//! to ask it to end.

use std::ffi::OsStr;
use std::fs;
use std::io;
use std::os::windows::ffi::OsStrExt;
use std::os::windows::process::CommandExt;
use std::process::{Command, Stdio};
use std::thread;
use std::time::{Duration, Instant};

use windows_sys::Win32::Foundation::{
    CloseHandle, HANDLE, HANDLE_FLAG_INHERIT, INVALID_HANDLE_VALUE, SetHandleInformation, WAIT_OBJECT_0, WAIT_TIMEOUT,
};
use windows_sys::Win32::Storage::FileSystem::SYNCHRONIZE;
use windows_sys::Win32::System::Console::{GetStdHandle, STD_ERROR_HANDLE, STD_INPUT_HANDLE, STD_OUTPUT_HANDLE};
use windows_sys::Win32::System::Threading::{
    CREATE_NO_WINDOW, CreateEventW, EVENT_MODIFY_STATE, OpenEventW, SetEvent, WaitForSingleObject,
};

use crate::error::{Context, Error, Result};
use crate::log;

pub const WAIT: Duration = Duration::from_secs(60);
const LOCK_WAIT: Duration = Duration::from_secs(1);
const START_TIMEOUT: Duration = Duration::from_secs(10);

/// A manual-reset named event. The loop creates it before taking its lock, so a held lock means the event exists;
/// asking a windowless process to end is SetEvent, and its wait wakes at once rather than sleeping out 60 s.
struct StopEvent(HANDLE);

impl StopEvent {
    fn create(name: &str) -> Result<StopEvent> {
        let name = wide(name);
        // SAFETY: the name is a NUL-terminated UTF-16 string; the event is manual-reset and initially unset.
        let handle = unsafe { CreateEventW(std::ptr::null(), 1, 0, name.as_ptr()) };
        if handle.is_null() {
            return Err(Error::new(format!(
                "creating the watcher stop event: {}",
                io::Error::last_os_error()
            )));
        }
        Ok(StopEvent(handle))
    }

    fn open(name: &str) -> Option<StopEvent> {
        let name = wide(name);
        // SAFETY: the name is a NUL-terminated UTF-16 string.
        let handle = unsafe { OpenEventW(EVENT_MODIFY_STATE | SYNCHRONIZE, 0, name.as_ptr()) };
        if handle.is_null() {
            None
        } else {
            Some(StopEvent(handle))
        }
    }

    fn signal(&self) -> Result<()> {
        // SAFETY: the handle is open for EVENT_MODIFY_STATE.
        if unsafe { SetEvent(self.0) } == 0 {
            Err(Error::new(format!(
                "signalling the watcher stop event: {}",
                io::Error::last_os_error()
            )))
        } else {
            Ok(())
        }
    }

    /// Waits up to `timeout` for the event; true when it was set.
    fn wait(&self, timeout: Duration) -> Result<bool> {
        let millis = timeout.as_millis().min(u32::MAX as u128) as u32;
        // SAFETY: the handle is valid for the wait.
        match unsafe { WaitForSingleObject(self.0, millis) } {
            WAIT_OBJECT_0 => Ok(true),
            WAIT_TIMEOUT => Ok(false),
            _ => Err(Error::new(format!(
                "waiting for the watcher stop event: {}",
                io::Error::last_os_error()
            ))),
        }
    }

    fn is_signaled(&self) -> Result<bool> {
        self.wait(Duration::ZERO)
    }
}

impl Drop for StopEvent {
    fn drop(&mut self) {
        // SAFETY: the handle was returned by CreateEventW/OpenEventW and is closed once.
        unsafe { CloseHandle(self.0) };
    }
}

fn wide(text: &str) -> Vec<u16> {
    OsStr::new(text).encode_wide().chain(std::iter::once(0)).collect()
}

/// A session-local event name derived from the support folder, so that separate test folders do not share one.
pub fn event_name(support_dir: &str) -> String {
    let mut hash: u64 = 0xcbf2_9ce4_8422_2325;
    for unit in support_dir.to_lowercase().encode_utf16() {
        hash ^= u64::from(unit);
        hash = hash.wrapping_mul(0x0000_0100_0000_01b3);
    }
    format!("Local\\MeetingMinutesRunnerWatch-{hash:016x}")
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum Outcome {
    Succeeded,
    Failed(String),
}

fn run_once(program: &str, arguments: &[&str]) -> Outcome {
    let mut command = Command::new(program);
    command
        .args(arguments)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .env("NoDefaultCurrentDirectoryInExePath", "1")
        .creation_flags(CREATE_NO_WINDOW);
    match command.spawn() {
        Ok(mut child) => match child.wait() {
            Ok(status) if status.success() => Outcome::Succeeded,
            Ok(status) => Outcome::Failed(format!("exited with {}", status.code().unwrap_or(-1))),
            Err(error) => Outcome::Failed(format!("waiting for {program}: {error}")),
        },
        Err(error) => Outcome::Failed(format!("could not start {program}: {error}")),
    }
}

/// Runs the loop until asked to end. Returns at once without starting the program when another loop holds the
/// lock. `wait` is the pause between two runs.
pub fn run_loop(
    program: &str,
    arguments: &[&str],
    lock_path: &str,
    stop_event: &str,
    log_dir: &str,
    wait: Duration,
) -> Result<()> {
    let stop = StopEvent::create(stop_event)?;
    let deadline = Instant::now() + LOCK_WAIT;
    let lock = loop {
        match super::take_lock(lock_path)? {
            Some(lock) => break lock,
            None if stop.is_signaled()? => return Ok(()),
            None if Instant::now() >= deadline => return Ok(()),
            None => thread::sleep(Duration::from_millis(20)),
        }
    };
    let result = (|| -> Result<()> {
        log::setup(log_dir, false).context(|| format!("opening the log in {log_dir}"))?;
        log::info("watcher started");
        let mut last: Option<Outcome> = None;
        loop {
            if stop.is_signaled()? {
                break;
            }
            let outcome = run_once(program, arguments);
            if last.as_ref() != Some(&outcome) {
                match (&last, &outcome) {
                    (None, Outcome::Succeeded) => {}
                    (_, Outcome::Succeeded) => log::info("run finished successfully"),
                    (_, Outcome::Failed(reason)) => log::warn(format!("run failed: {reason}")),
                }
                last = Some(outcome);
            }
            if stop.is_signaled()? {
                break;
            }
            if stop.wait(wait)? {
                break;
            }
        }
        log::info("watcher stopped");
        Ok(())
    })();
    // Close the event before the lock is released, so a new loop does not open an event left in the set state.
    drop(stop);
    drop(lock);
    result
}

pub fn loop_running(lock_path: &str) -> Result<bool> {
    super::lock_held(lock_path)
}

/// Asks a running loop to end and waits until it has released its lock.
pub fn end_loop(lock_path: &str, stop_event: &str, timeout: Duration) -> Result<()> {
    if !loop_running(lock_path)? {
        return Ok(());
    }
    let event = StopEvent::open(stop_event)
        .ok_or_else(|| Error::new("the watcher loop is running, but its stop event could not be opened"))?;
    event.signal()?;
    drop(event);
    let deadline = Instant::now() + timeout;
    loop {
        if !loop_running(lock_path)? {
            return Ok(());
        }
        if Instant::now() >= deadline {
            return Err(Error::new(format!(
                "the watcher loop did not end within {} s",
                timeout.as_secs()
            )));
        }
        thread::sleep(Duration::from_millis(20));
    }
}

/// Keeps the watcher from inheriting this process's standard handles, so a caller reading a pipe from this
/// process reaches its end when this process exits even while the watcher runs.
fn clear_std_handle_inheritance() -> Result<()> {
    for id in [STD_INPUT_HANDLE, STD_OUTPUT_HANDLE, STD_ERROR_HANDLE] {
        // SAFETY: GetStdHandle only returns a borrowed handle for this process's standard device.
        let handle = unsafe { GetStdHandle(id) };
        if handle.is_null() || handle == INVALID_HANDLE_VALUE {
            continue;
        }
        // SAFETY: the handle belongs to this process and clearing the inherit flag only affects children.
        if unsafe { SetHandleInformation(handle, HANDLE_FLAG_INHERIT, 0) } == 0 {
            return Err(Error::new(format!(
                "clearing the inherit flag of a standard handle: {}",
                io::Error::last_os_error()
            )));
        }
    }
    Ok(())
}

/// Starts the installed watcher program in `support_dir` without a window and waits until it holds its lock.
pub fn start_loop(program: &str, lock_path: &str, support_dir: &str) -> Result<()> {
    clear_std_handle_inheritance()?;
    fs::create_dir_all(support_dir).context(|| format!("making {support_dir}"))?;
    let mut command = Command::new(program);
    command
        .current_dir(support_dir)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .env("NoDefaultCurrentDirectoryInExePath", "1")
        .creation_flags(CREATE_NO_WINDOW);
    let mut child = command.spawn().context(|| format!("starting {program}"))?;
    let deadline = Instant::now() + START_TIMEOUT;
    loop {
        if loop_running(lock_path)? {
            return Ok(());
        }
        if let Some(status) = child.try_wait().context(|| format!("waiting for {program}"))? {
            return Err(Error::new(format!(
                "{program} exited before it took its lock: {status}"
            )));
        }
        if Instant::now() >= deadline {
            let _ = child.kill();
            let _ = child.wait();
            return Err(Error::new(format!(
                "{program} did not take its lock within {} s",
                START_TIMEOUT.as_secs()
            )));
        }
        thread::sleep(Duration::from_millis(20));
    }
}

/// The watch program's entry point: run the installed runner against the default support folder.
pub fn main() {
    let program = super::installed_program();
    let lock_path = super::watch_lock_path();
    let stop_event = super::watch_event_name();
    let log_dir = super::log_dir();
    let arguments = ["run"];
    if let Err(error) = run_loop(&program, &arguments, &lock_path, &stop_event, &log_dir, WAIT) {
        // There is no console to write to; the runner's log is the place, when it could be opened.
        log::error(format!("the watcher failed: {error}"));
        std::process::exit(1);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs::{self, OpenOptions};
    use std::io::Write;
    use std::path::{Path, PathBuf};
    use std::sync::atomic::{AtomicU32, Ordering};
    use std::sync::{Mutex, mpsc};
    use std::time::{SystemTime, UNIX_EPOCH};

    static TEST_LOCK: Mutex<()> = Mutex::new(());
    static COUNTER: AtomicU32 = AtomicU32::new(0);

    struct TempDir(PathBuf);

    impl TempDir {
        fn new() -> TempDir {
            let count = COUNTER.fetch_add(1, Ordering::Relaxed);
            let nanos = SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .unwrap_or_default()
                .as_nanos();
            let path = std::env::temp_dir().join(format!("mmr-watch-test-{}-{nanos}-{count}", std::process::id()));
            fs::create_dir_all(&path).unwrap();
            TempDir(path)
        }

        fn path(&self, name: &str) -> String {
            crate::stages::join(&self.0.to_string_lossy(), name)
        }
    }

    impl Drop for TempDir {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    /// The stand-in program: a copy of this test binary named `stand-in.exe` that counts its starts in a file
    /// beside itself and exits with the code in the `exit` file, or waits for `release` when `gate` exists.
    #[test]
    fn stand_in_program() {
        let exe = std::env::current_exe().unwrap();
        if exe.file_stem().and_then(|stem| stem.to_str()) != Some("stand-in") {
            return;
        }
        let dir = exe.parent().unwrap();
        {
            let mut file = OpenOptions::new()
                .create(true)
                .append(true)
                .open(dir.join("counter"))
                .unwrap();
            file.write_all(b"start\n").unwrap();
        }
        if dir.join("gate").exists() {
            fs::write(dir.join("started"), b"started").unwrap();
            let deadline = Instant::now() + Duration::from_secs(30);
            while !dir.join("release").exists() {
                assert!(Instant::now() < deadline, "the stand-in was never released");
                thread::sleep(Duration::from_millis(10));
            }
            fs::write(dir.join("finished"), b"finished").unwrap();
        }
        let code: i32 = fs::read_to_string(dir.join("exit"))
            .ok()
            .and_then(|code| code.trim().parse().ok())
            .unwrap_or(0);
        std::process::exit(code);
    }

    fn fixture_args() -> Vec<&'static str> {
        vec![
            "--exact",
            "platform::windows::watch::tests::stand_in_program",
            "--nocapture",
        ]
    }

    struct LoopGuard {
        lock: String,
        event: String,
    }

    impl LoopGuard {
        fn new(lock: &str, event: &str) -> LoopGuard {
            LoopGuard {
                lock: lock.to_string(),
                event: event.to_string(),
            }
        }
    }

    impl Drop for LoopGuard {
        fn drop(&mut self) {
            if !loop_running(&self.lock).unwrap_or(false) {
                return;
            }
            if let Some(event) = StopEvent::open(&self.event) {
                let _ = event.signal();
            }
            let deadline = Instant::now() + Duration::from_secs(5);
            while loop_running(&self.lock).unwrap_or(false) && Instant::now() < deadline {
                thread::sleep(Duration::from_millis(20));
            }
        }
    }

    struct StandIn {
        program: String,
        dir: TempDir,
        lock: String,
        event: String,
        log_dir: String,
    }

    impl StandIn {
        fn new() -> StandIn {
            let dir = TempDir::new();
            fs::create_dir_all(dir.path("logs")).unwrap();
            let program = dir.path("stand-in.exe");
            fs::copy(std::env::current_exe().unwrap(), &program).unwrap();
            let support = dir.path("support");
            fs::create_dir_all(&support).unwrap();
            let lock = dir.path("support/watch.lock");
            let event = event_name(&support);
            let log_dir = dir.path("logs");
            StandIn {
                program,
                dir,
                lock,
                event,
                log_dir,
            }
        }

        fn count(&self) -> usize {
            fs::read_to_string(self.dir.path("counter"))
                .map(|text| text.lines().count())
                .unwrap_or(0)
        }

        fn wait_for_count(&self, wanted: usize) {
            let deadline = Instant::now() + Duration::from_secs(15);
            while self.count() < wanted {
                assert!(
                    Instant::now() < deadline,
                    "the stand-in started {} times, wanted {wanted}",
                    self.count()
                );
                thread::sleep(Duration::from_millis(10));
            }
        }

        fn signal_stop(&self) {
            StopEvent::open(&self.event)
                .expect("the loop created its stop event")
                .signal()
                .unwrap();
        }

        fn start(&self, wait: Duration) -> (mpsc::Receiver<Result<()>>, thread::JoinHandle<()>) {
            let (tx, rx) = mpsc::channel();
            let program = self.program.clone();
            let lock = self.lock.clone();
            let event = self.event.clone();
            let log_dir = self.log_dir.clone();
            let args = fixture_args();
            let handle = thread::spawn(move || {
                let result = run_loop(&program, &args, &lock, &event, &log_dir, wait);
                let _ = tx.send(result);
            });
            (rx, handle)
        }

        fn log(&self) -> String {
            fs::read_to_string(self.dir.path("logs/runner.log")).unwrap_or_default()
        }
    }

    fn wait_for_file(path: &str) {
        let deadline = Instant::now() + Duration::from_secs(15);
        while !Path::new(path).exists() {
            assert!(Instant::now() < deadline, "{path} did not appear");
            thread::sleep(Duration::from_millis(10));
        }
    }

    #[test]
    fn the_loop_starts_the_program_again_after_the_wait() {
        let _guard = TEST_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let stand_in = StandIn::new();
        let (rx, handle) = stand_in.start(Duration::from_millis(20));
        stand_in.wait_for_count(2);
        stand_in.signal_stop();
        let result = rx.recv_timeout(Duration::from_secs(5)).expect("the loop stopped");
        assert!(result.is_ok(), "{result:?}");
        handle.join().unwrap();
        assert!(stand_in.log().contains("watcher started"), "{}", stand_in.log());
    }

    #[test]
    fn a_failing_run_does_not_end_the_loop_and_is_logged_once_for_the_same_failure() {
        let _guard = TEST_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let stand_in = StandIn::new();
        fs::write(stand_in.dir.path("exit"), b"7").unwrap();
        let (rx, handle) = stand_in.start(Duration::from_millis(20));
        stand_in.wait_for_count(2);
        assert!(rx.try_recv().is_err(), "the loop ended after a failing run");
        stand_in.signal_stop();
        let result = rx.recv_timeout(Duration::from_secs(5)).expect("the loop stopped");
        assert!(result.is_ok(), "{result:?}");
        handle.join().unwrap();
        let log = stand_in.log();
        assert_eq!(log.matches("run failed: exited with 7").count(), 1, "{log}");
    }

    #[test]
    fn a_second_loop_ends_at_once_without_starting_the_program() {
        let _guard = TEST_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let stand_in = StandIn::new();
        let (rx, handle) = stand_in.start(Duration::from_secs(30));
        stand_in.wait_for_count(1);
        let started = Instant::now();
        let second = run_loop(
            &stand_in.program,
            &fixture_args(),
            &stand_in.lock,
            &stand_in.event,
            &stand_in.log_dir,
            Duration::from_secs(30),
        );
        assert!(second.is_ok(), "{second:?}");
        assert!(started.elapsed() < Duration::from_secs(2));
        assert_eq!(stand_in.count(), 1);
        stand_in.signal_stop();
        let result = rx.recv_timeout(Duration::from_secs(5)).expect("the first loop stopped");
        assert!(result.is_ok(), "{result:?}");
        handle.join().unwrap();
    }

    #[test]
    fn being_asked_to_end_wakes_the_wait_at_once() {
        let _guard = TEST_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let stand_in = StandIn::new();
        let (rx, handle) = stand_in.start(Duration::from_secs(30));
        stand_in.wait_for_count(1);
        stand_in.signal_stop();
        let result = rx.recv_timeout(Duration::from_secs(3)).expect("the wait was not woken");
        assert!(result.is_ok(), "{result:?}");
        handle.join().unwrap();
        assert_eq!(stand_in.count(), 1);
    }

    #[test]
    fn being_asked_to_end_during_a_run_lets_that_run_finish() {
        let _guard = TEST_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let stand_in = StandIn::new();
        fs::write(stand_in.dir.path("gate"), b"gate").unwrap();
        let started = stand_in.dir.path("started");
        let release = stand_in.dir.path("release");
        let finished = stand_in.dir.path("finished");
        let (rx, handle) = stand_in.start(Duration::from_millis(20));
        wait_for_file(&started);
        stand_in.signal_stop();
        assert!(
            rx.recv_timeout(Duration::from_millis(250)).is_err(),
            "the loop ended before the running program finished"
        );
        fs::write(&release, b"go").unwrap();
        let result = rx.recv_timeout(Duration::from_secs(5)).expect("the loop stopped");
        assert!(result.is_ok(), "{result:?}");
        handle.join().unwrap();
        assert!(Path::new(&finished).exists(), "the run in progress did not finish");
        assert_eq!(stand_in.count(), 1, "another run started after the stop request");
    }

    #[test]
    fn the_loop_waits_for_a_lock_holder_that_lets_go_shortly() {
        let _test_lock = TEST_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let stand_in = StandIn::new();
        let guard = LoopGuard::new(&stand_in.lock, &stand_in.event);
        let held = super::super::take_lock(&stand_in.lock).unwrap().unwrap();
        let (rx, handle) = stand_in.start(Duration::from_millis(20));
        let early = rx.recv_timeout(Duration::from_millis(300));
        assert!(
            early.is_err(),
            "the loop gave up while the holder still had the lock: {early:?}"
        );
        drop(held);
        stand_in.wait_for_count(1);
        stand_in.signal_stop();
        let result = rx.recv_timeout(Duration::from_secs(5)).expect("the loop stopped");
        assert!(result.is_ok(), "{result:?}");
        handle.join().unwrap();
        drop(guard);
    }
}
