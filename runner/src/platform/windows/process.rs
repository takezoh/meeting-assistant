//! Bounded processing commands for the Windows backend, with a job object for process lifetime control.

use std::fs::File;
use std::io::{self, Read, Write};
use std::os::windows::io::AsRawHandle;
use std::os::windows::process::CommandExt;
use std::process::{Child, Command, Stdio};
use std::sync::mpsc::{self, RecvTimeoutError, TryRecvError};
use std::thread;
use std::time::{Duration, Instant};

use windows_sys::Win32::Foundation::{CloseHandle, HANDLE, INVALID_HANDLE_VALUE, WAIT_OBJECT_0, WAIT_TIMEOUT};
use windows_sys::Win32::System::Diagnostics::ToolHelp::{
    CreateToolhelp32Snapshot, TH32CS_SNAPTHREAD, THREADENTRY32, Thread32First, Thread32Next,
};
use windows_sys::Win32::System::JobObjects::{
    AssignProcessToJobObject, CreateJobObjectW, JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE,
    JOBOBJECT_BASIC_ACCOUNTING_INFORMATION, JOBOBJECT_EXTENDED_LIMIT_INFORMATION, JobObjectBasicAccountingInformation,
    JobObjectExtendedLimitInformation, QueryInformationJobObject, SetInformationJobObject, TerminateJobObject,
};
use windows_sys::Win32::System::Threading::{
    CREATE_NO_WINDOW, CREATE_SUSPENDED, GetExitCodeProcess, OpenThread, ResumeThread, THREAD_SUSPEND_RESUME,
    TerminateProcess, WaitForSingleObject,
};

use crate::error::{Context, Error, Result};
use crate::protocol::MAX_JSON;

const MAX_LOG: u64 = 4 * 1024 * 1024;
const POLL: Duration = Duration::from_millis(20);
const CLEANUP_WAIT: Duration = Duration::from_secs(10);

#[derive(Debug)]
pub struct Completed {
    pub code: i32,
    pub stdout: Vec<u8>,
    pub stderr: Vec<u8>,
}

pub(crate) struct Job(HANDLE);

impl Drop for Job {
    fn drop(&mut self) {
        // SAFETY: the handle was created by this job and is closed once.
        unsafe { CloseHandle(self.0) };
    }
}

pub(crate) fn create_job() -> Result<Job> {
    // SAFETY: unnamed job with no inheritable handle.
    let handle = unsafe { CreateJobObjectW(std::ptr::null(), std::ptr::null()) };
    if handle.is_null() {
        return Err(Error::new(format!(
            "creating a job object: {}",
            io::Error::last_os_error()
        )));
    }
    let job = Job(handle);
    let mut info: JOBOBJECT_EXTENDED_LIMIT_INFORMATION = unsafe { std::mem::zeroed() };
    info.BasicLimitInformation.LimitFlags = JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE;
    // SAFETY: `info` is a valid extended limit structure for the call.
    let ok = unsafe {
        SetInformationJobObject(
            job.0,
            JobObjectExtendedLimitInformation,
            &info as *const _ as *const core::ffi::c_void,
            std::mem::size_of_val(&info) as u32,
        )
    };
    if ok == 0 {
        return Err(Error::new(format!(
            "configuring a job object: {}",
            io::Error::last_os_error()
        )));
    }
    Ok(job)
}

fn active_processes(job: HANDLE) -> io::Result<u32> {
    let mut info: JOBOBJECT_BASIC_ACCOUNTING_INFORMATION = unsafe { std::mem::zeroed() };
    // SAFETY: `info` is a valid destination for the accounting information.
    let ok = unsafe {
        QueryInformationJobObject(
            job,
            JobObjectBasicAccountingInformation,
            &mut info as *mut _ as *mut core::ffi::c_void,
            std::mem::size_of_val(&info) as u32,
            std::ptr::null_mut(),
        )
    };
    if ok == 0 {
        Err(io::Error::last_os_error())
    } else {
        Ok(info.ActiveProcesses)
    }
}

fn resume_snapshot(snapshot: HANDLE, pid: u32) -> io::Result<usize> {
    let mut entry: THREADENTRY32 = unsafe { std::mem::zeroed() };
    entry.dwSize = std::mem::size_of::<THREADENTRY32>() as u32;
    let mut resumed = 0;
    // SAFETY: `entry` is initialized with its size and the snapshot is valid.
    let mut ok = unsafe { Thread32First(snapshot, &mut entry) };
    while ok != 0 {
        if entry.th32OwnerProcessID == pid {
            // SAFETY: opening a thread of our newly spawned suspended child.
            let thread = unsafe { OpenThread(THREAD_SUSPEND_RESUME, 0, entry.th32ThreadID) };
            if !thread.is_null() {
                // SAFETY: the thread handle is open for this call.
                let previous = unsafe { ResumeThread(thread) };
                // SAFETY: the handle was opened above and is not used again.
                unsafe { CloseHandle(thread) };
                if previous != u32::MAX {
                    resumed += 1;
                }
            }
        }
        // SAFETY: `entry` remains valid for the enumeration.
        ok = unsafe { Thread32Next(snapshot, &mut entry) };
    }
    Ok(resumed)
}

fn resume_process(pid: u32) -> io::Result<usize> {
    // SAFETY: the snapshot is closed before returning.
    let snapshot = unsafe { CreateToolhelp32Snapshot(TH32CS_SNAPTHREAD, 0) };
    if snapshot == INVALID_HANDLE_VALUE || snapshot.is_null() {
        return Err(io::Error::last_os_error());
    }
    let result = resume_snapshot(snapshot, pid);
    // SAFETY: the snapshot handle was created above.
    unsafe { CloseHandle(snapshot) };
    result
}

struct RawProcess {
    process: HANDLE,
    thread: Option<HANDLE>,
}

impl Drop for RawProcess {
    fn drop(&mut self) {
        if let Some(thread) = self.thread.take() {
            // SAFETY: the thread handle was created for this process and is owned here.
            unsafe { CloseHandle(thread) };
        }
        if !self.process.is_null() && self.process != INVALID_HANDLE_VALUE {
            // SAFETY: the process handle was created for this process and is owned here.
            unsafe { CloseHandle(self.process) };
        }
    }
}

enum Process {
    Child(Child),
    Raw(RawProcess),
}

impl Process {
    fn raw_handle(&self) -> HANDLE {
        match self {
            Process::Child(child) => child.as_raw_handle() as HANDLE,
            Process::Raw(raw) => raw.process,
        }
    }

    fn try_wait_code(&mut self) -> io::Result<Option<i32>> {
        match self {
            Process::Child(child) => Ok(child.try_wait()?.map(|status| status.code().unwrap_or(-1))),
            Process::Raw(raw) => {
                // SAFETY: the process handle is valid for the call.
                let wait = unsafe { WaitForSingleObject(raw.process, 0) };
                if wait == WAIT_OBJECT_0 {
                    let mut code = 0u32;
                    // SAFETY: the process exited and `code` is a valid destination.
                    if unsafe { GetExitCodeProcess(raw.process, &mut code) } == 0 {
                        Err(io::Error::last_os_error())
                    } else {
                        Ok(Some(code as i32))
                    }
                } else if wait == WAIT_TIMEOUT {
                    Ok(None)
                } else {
                    Err(io::Error::last_os_error())
                }
            }
        }
    }

    fn kill(&mut self) {
        match self {
            Process::Child(child) => {
                let _ = child.kill();
            }
            Process::Raw(raw) => {
                // SAFETY: terminating the suspended or running process we created is the intended fallback.
                let _ = unsafe { TerminateProcess(raw.process, 1) };
            }
        }
    }

    fn wait_exit(&mut self, timeout: Duration) -> Result<bool> {
        let deadline = Instant::now() + timeout;
        loop {
            match self.try_wait_code().context(|| "waiting for a child process".into())? {
                Some(_) => return Ok(true),
                None if Instant::now() >= deadline => return Ok(false),
                None => thread::sleep(Duration::from_millis(10)),
            }
        }
    }

    fn resume(&mut self) -> io::Result<usize> {
        match self {
            Process::Child(child) => resume_process(child.id()),
            Process::Raw(raw) => match raw.thread.take() {
                Some(thread) => {
                    // SAFETY: the thread handle is the suspended primary thread of this process.
                    let previous = unsafe { ResumeThread(thread) };
                    // SAFETY: the handle was taken out of `raw` and is not used again.
                    unsafe { CloseHandle(thread) };
                    if previous == u32::MAX {
                        Err(io::Error::last_os_error())
                    } else {
                        Ok(1)
                    }
                }
                None => Ok(0),
            },
        }
    }
}

fn stop_suspended(job: &Job, process: &mut Process) {
    // SAFETY: the job and process handles are valid; the suspended process must not run.
    unsafe {
        TerminateJobObject(job.0, 1);
    }
    process.kill();
    let _ = process.wait_exit(Duration::from_secs(2));
}

fn wait_for_empty_job(job: HANDLE, timeout: Duration) -> io::Result<bool> {
    let deadline = Instant::now() + timeout;
    loop {
        if active_processes(job)? == 0 {
            return Ok(true);
        }
        if Instant::now() >= deadline {
            return Ok(false);
        }
        thread::sleep(Duration::from_millis(10));
    }
}

#[derive(Clone, Copy)]
enum StreamKind {
    Stdout,
    Stderr,
}

fn read_capped(mut pipe: impl Read, max: u64, program: &str) -> Result<Vec<u8>> {
    let mut bytes = Vec::new();
    let mut buffer = [0; 16 * 1024];
    loop {
        match pipe.read(&mut buffer) {
            Ok(0) => return Ok(bytes),
            Ok(count) if bytes.len() as u64 + count as u64 <= max => bytes.extend_from_slice(&buffer[..count]),
            Ok(_) => {
                return Err(Error::new(
                    "processing command exceeded the stdout or stderr size limit",
                ));
            }
            Err(error) if error.kind() == io::ErrorKind::Interrupted => {}
            Err(error) => return Err(Error::new(format!("reading {program}'s output: {error}"))),
        }
    }
}

pub(crate) struct Spawned {
    process: Process,
    stdin: Option<Box<dyn Write + Send>>,
    stdout: Box<dyn Read + Send>,
    stderr: Box<dyn Read + Send>,
}

/// A process created suspended and waiting to be assigned to a job before it is resumed.
pub(crate) struct Suspended(Process);

impl Suspended {
    pub(crate) fn from_raw(process: HANDLE, thread: HANDLE) -> Suspended {
        Suspended(Process::Raw(RawProcess {
            process,
            thread: Some(thread),
        }))
    }

    /// Assigns the suspended process to `job`. On failure the process is terminated and never resumed.
    pub(crate) fn assign(&mut self, job: &Job, program: &str) -> Result<()> {
        // SAFETY: the child handle is valid and the process is still suspended.
        if unsafe { AssignProcessToJobObject(job.0, self.0.raw_handle()) } == 0 {
            let error = io::Error::last_os_error();
            stop_suspended(job, &mut self.0);
            return Err(Error::new(format!("could not put {program} in a job object: {error}")));
        }
        Ok(())
    }

    pub(crate) fn into_spawned(self, stdin: Option<File>, stdout: File, stderr: File) -> Spawned {
        Spawned {
            process: self.0,
            stdin: stdin.map(|file| Box::new(file) as Box<dyn Write + Send>),
            stdout: Box::new(stdout),
            stderr: Box::new(stderr),
        }
    }
}

pub(crate) fn validate_input(input: &[u8]) -> Result<()> {
    if input.len() as u64 > MAX_JSON {
        return Err(Error::new("processing input exceeds the size limit"));
    }
    Ok(())
}

pub(crate) fn supervise(
    spawned: Spawned,
    job: Job,
    program: &str,
    input: &[u8],
    timeout: Duration,
    should_stop: &dyn Fn() -> bool,
) -> Result<Option<Completed>> {
    let Spawned {
        mut process,
        stdin: mut stdin_pipe,
        stdout: stdout_pipe,
        stderr: stderr_pipe,
    } = spawned;
    let program = program.to_string();
    let (tx, rx) = mpsc::channel::<(StreamKind, Result<Vec<u8>>)>();
    let stdout_tx = tx.clone();
    let stdout_program = program.clone();
    let stdout_reader = match thread::Builder::new().name("stdout-reader".into()).spawn(move || {
        let result = read_capped(stdout_pipe, MAX_JSON, &stdout_program);
        let _ = stdout_tx.send((StreamKind::Stdout, result));
    }) {
        Ok(handle) => handle,
        Err(error) => {
            stop_suspended(&job, &mut process);
            return Err(Error::new(format!("starting an output reader: {error}")));
        }
    };
    let stderr_program = program.clone();
    let stderr_reader = match thread::Builder::new().name("stderr-reader".into()).spawn(move || {
        let result = read_capped(stderr_pipe, MAX_LOG, &stderr_program);
        let _ = tx.send((StreamKind::Stderr, result));
    }) {
        Ok(handle) => handle,
        Err(error) => {
            stop_suspended(&job, &mut process);
            return Err(Error::new(format!("starting an output reader: {error}")));
        }
    };
    let writer = if input.is_empty() {
        stdin_pipe.take();
        None
    } else {
        let mut stdin = stdin_pipe.take().expect("piped stdin");
        let bytes = input.to_vec();
        let (done_tx, done_rx) = mpsc::channel();
        match thread::Builder::new().name("stdin-writer".into()).spawn(move || {
            let _ = stdin.write_all(&bytes);
            let _ = done_tx.send(());
        }) {
            Ok(handle) => Some((handle, done_rx)),
            Err(error) => {
                stop_suspended(&job, &mut process);
                return Err(Error::new(format!("starting the input writer: {error}")));
            }
        }
    };

    match process.resume() {
        Ok(count) if count > 0 => {}
        Ok(_) => {
            stop_suspended(&job, &mut process);
            return Err(Error::new(format!("starting {program}: no thread was resumed")));
        }
        Err(error) => {
            stop_suspended(&job, &mut process);
            return Err(Error::new(format!("starting {program}: {error}")));
        }
    }

    enum Ending {
        Exited(i32),
        Paused,
        TimedOut,
        Failed(Error),
    }
    let started = Instant::now();
    let mut last_pause_check = started;
    let mut stdout_result: Option<Result<Vec<u8>>> = None;
    let mut stderr_result: Option<Result<Vec<u8>>> = None;
    let ending = loop {
        let mut stream_error = None;
        loop {
            match rx.try_recv() {
                Ok((StreamKind::Stdout, result)) => {
                    if let Err(error) = &result {
                        stream_error = Some(Error::new(error.to_string()));
                    }
                    stdout_result = Some(result);
                }
                Ok((StreamKind::Stderr, result)) => {
                    if let Err(error) = &result {
                        stream_error = Some(Error::new(error.to_string()));
                    }
                    stderr_result = Some(result);
                }
                Err(TryRecvError::Empty | TryRecvError::Disconnected) => break,
            }
        }
        if let Some(error) = stream_error {
            break Ending::Failed(error);
        }
        match process.try_wait_code() {
            Ok(Some(code)) => break Ending::Exited(code),
            Ok(None) => {}
            Err(error) => break Ending::Failed(Error::new(format!("waiting for {program}: {error}"))),
        }
        if started.elapsed() >= timeout {
            break Ending::TimedOut;
        }
        if last_pause_check.elapsed() >= Duration::from_secs(1) {
            if should_stop() {
                break Ending::Paused;
            }
            last_pause_check = Instant::now();
        }
        thread::sleep(POLL);
    };

    // End the job even after a normal exit, so a descendant cannot keep the pipes open or outlive the command.
    let mut cleanup_error: Option<Error> = None;
    // SAFETY: the job handle is valid for the call.
    if unsafe { TerminateJobObject(job.0, 1) } == 0 {
        cleanup_error = Some(Error::new(format!(
            "could not stop processes started by {program}: {}",
            io::Error::last_os_error()
        )));
    }
    let exited = matches!(ending, Ending::Exited(_));
    if !exited {
        match process.wait_exit(CLEANUP_WAIT) {
            Ok(true) => {}
            Ok(false) | Err(_) => {
                process.kill();
                if !matches!(process.wait_exit(Duration::from_secs(2)), Ok(true)) {
                    cleanup_error
                        .get_or_insert_with(|| Error::new(format!("could not stop {program} after it was terminated")));
                }
            }
        }
    }
    match wait_for_empty_job(job.0, CLEANUP_WAIT) {
        Ok(true) => {}
        Ok(false) => {
            cleanup_error.get_or_insert_with(|| {
                Error::new(format!(
                    "processes started by {program} were still alive after termination"
                ))
            });
        }
        Err(error) => {
            cleanup_error.get_or_insert_with(|| Error::new(format!("checking the job of {program}: {error}")));
        }
    }
    // Closing the job is the kill-on-close fallback.
    drop(job);

    let mut workers_stopped = true;
    let mut writer_handle = None;
    if let Some((handle, done_rx)) = writer {
        match done_rx.recv_timeout(Duration::from_secs(5)) {
            Ok(()) => writer_handle = Some(handle),
            Err(RecvTimeoutError::Timeout | RecvTimeoutError::Disconnected) => workers_stopped = false,
        }
    }
    if let Some(handle) = writer_handle {
        let _ = handle.join();
    }

    let workers_deadline = Instant::now() + Duration::from_secs(5);
    while stdout_result.is_none() || stderr_result.is_none() {
        let remaining = workers_deadline.saturating_duration_since(Instant::now());
        if remaining.is_zero() {
            workers_stopped = false;
            break;
        }
        match rx.recv_timeout(remaining) {
            Ok((StreamKind::Stdout, result)) => stdout_result = Some(result),
            Ok((StreamKind::Stderr, result)) => stderr_result = Some(result),
            Err(RecvTimeoutError::Timeout | RecvTimeoutError::Disconnected) => {
                workers_stopped = false;
                break;
            }
        }
    }
    if stdout_result.is_some() && stderr_result.is_some() {
        let _ = stdout_reader.join();
        let _ = stderr_reader.join();
    } else {
        workers_stopped = false;
    }
    if !workers_stopped {
        cleanup_error.get_or_insert_with(|| Error::new(format!("could not stop the workers of {program}")));
    }
    if let Some(error) = cleanup_error {
        return Err(error);
    }

    match ending {
        Ending::Paused => Ok(None),
        Ending::TimedOut => Err(Error::new(format!(
            "{program} did not finish within {} s",
            timeout.as_secs()
        ))),
        Ending::Failed(error) => Err(error),
        Ending::Exited(code) => {
            let stdout = stdout_result.expect("reader result")?;
            let stderr = stderr_result.expect("reader result")?;
            Ok(Some(Completed { code, stdout, stderr }))
        }
    }
}

pub fn run(
    mut command: Command,
    input: &[u8],
    timeout: Duration,
    should_stop: &dyn Fn() -> bool,
    limit_files: bool,
) -> Result<Option<Completed>> {
    if should_stop() {
        return Ok(None);
    }
    if limit_files {
        return Err(Error::new("file size limits are not available on Windows"));
    }
    validate_input(input)?;
    command.env("NoDefaultCurrentDirectoryInExePath", "1");
    let program = command.get_program().to_string_lossy().into_owned();
    if input.is_empty() {
        command.stdin(Stdio::null());
    } else {
        command.stdin(Stdio::piped());
    }
    command.stdout(Stdio::piped()).stderr(Stdio::piped());
    command.creation_flags(CREATE_SUSPENDED | CREATE_NO_WINDOW);
    let job = create_job()?;
    let mut child = command.spawn().context(|| format!("starting {program}"))?;
    let stdin = child.stdin.take();
    let stdout_pipe = child.stdout.take().expect("piped stdout");
    let stderr_pipe = child.stderr.take().expect("piped stderr");
    let mut process = Process::Child(child);
    // SAFETY: the child handle is valid and the process is still suspended.
    if unsafe { AssignProcessToJobObject(job.0, process.raw_handle()) } == 0 {
        let error = io::Error::last_os_error();
        stop_suspended(&job, &mut process);
        return Err(Error::new(format!("could not put {program} in a job object: {error}")));
    }
    let spawned = Spawned {
        process,
        stdin: stdin.map(|pipe| Box::new(pipe) as Box<dyn Write + Send>),
        stdout: Box::new(stdout_pipe),
        stderr: Box::new(stderr_pipe),
    };
    supervise(spawned, job, &program, input, timeout, should_stop)
}

pub fn custom(
    _executable: &str,
    _inputs: &[&str],
    _read_dir: Option<&str>,
    _output: Option<&str>,
    _extra_read: &[crate::platform::ReadGrant],
    _network: bool,
) -> Result<Command> {
    Err(Error::new(
        "custom processing scripts require an OS sandbox, which is not available on Windows yet",
    ))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;
    use std::os::windows::fs::OpenOptionsExt;
    use std::path::{Path, PathBuf};

    use crate::files::unique_name;

    fn temp_dir() -> PathBuf {
        let dir = std::env::temp_dir().join(unique_name("mmr-win-proc-"));
        fs::create_dir_all(&dir).unwrap();
        dir
    }

    fn write_script(dir: &Path, name: &str, body: &str) -> PathBuf {
        let path = dir.join(name);
        fs::write(&path, body).unwrap();
        path
    }

    fn powershell(args: &[&str]) -> Command {
        let mut command = Command::new("powershell.exe");
        command.args(["-NoProfile", "-NonInteractive", "-ExecutionPolicy", "Bypass"]);
        command.args(args);
        command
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

    const HOLD_LOCK: &str = r#"
param([string]$Lock, [string]$Ready)
$stream = [System.IO.File]::Open($Lock, 'OpenOrCreate', 'ReadWrite', 'None')
[System.IO.File]::WriteAllText($Ready, 'ready')
Start-Sleep -Seconds 60
"#;

    #[test]
    fn a_grandchild_that_outlives_its_parent_is_gone_afterwards() {
        let dir = temp_dir();
        let child = write_script(&dir, "child.ps1", HOLD_LOCK);
        let leader = write_script(
            &dir,
            "leader.ps1",
            r#"
param([string]$Child, [string]$Lock, [string]$Ready)
$p = Start-Process -FilePath 'powershell.exe' -ArgumentList @('-NoProfile','-NonInteractive','-ExecutionPolicy','Bypass','-File',$Child,$Lock,$Ready) -WindowStyle Hidden -PassThru
while (-not (Test-Path $Ready)) { Start-Sleep -Milliseconds 25 }
[Console]::Out.WriteLine('leader done')
exit 0
"#,
        );
        let lock = dir.join("grandchild.lock");
        let ready = dir.join("grandchild.ready");
        let command = powershell(&[
            "-File",
            leader.to_str().unwrap(),
            child.to_str().unwrap(),
            lock.to_str().unwrap(),
            ready.to_str().unwrap(),
        ]);
        let completed = run(command, &[], Duration::from_secs(30), &|| false, false)
            .unwrap()
            .expect("the leader exits normally");
        assert_eq!(completed.code, 0);
        assert!(String::from_utf8_lossy(&completed.stdout).contains("leader done"));
        assert!(ready.exists(), "the grandchild started before the leader exited");
        assert!(lock_is_free(&lock), "the grandchild is still running");
        let _ = fs::remove_dir_all(dir);
    }

    #[test]
    fn a_command_that_does_not_end_is_stopped_at_the_timeout_with_its_child() {
        let dir = temp_dir();
        let script = write_script(&dir, "hold.ps1", HOLD_LOCK);
        let lock = dir.join("hold.lock");
        let ready = dir.join("hold.ready");
        let command = powershell(&[
            "-File",
            script.to_str().unwrap(),
            lock.to_str().unwrap(),
            ready.to_str().unwrap(),
        ]);
        let input = vec![b'x'; 1024 * 1024];
        let error = run(command, &input, Duration::from_secs(5), &|| false, false).unwrap_err();
        assert!(error.to_string().contains("did not finish within"), "{error}");
        assert!(ready.exists(), "the child started before the timeout");
        assert!(lock_is_free(&lock), "the child is still running");
        let _ = fs::remove_dir_all(dir);
    }

    #[test]
    fn a_pause_returns_none_and_stops_the_command() {
        let dir = temp_dir();
        let script = write_script(&dir, "pause.ps1", HOLD_LOCK);
        let lock = dir.join("pause.lock");
        let ready = dir.join("pause.ready");
        let command = powershell(&[
            "-File",
            script.to_str().unwrap(),
            lock.to_str().unwrap(),
            ready.to_str().unwrap(),
        ]);
        let should_stop = || ready.exists();
        let result = run(command, &[], Duration::from_secs(30), &should_stop, false).unwrap();
        assert!(result.is_none());
        assert!(ready.exists());
        assert!(lock_is_free(&lock), "the paused command is still running");
        let _ = fs::remove_dir_all(dir);
    }

    #[test]
    fn output_over_the_limit_fails() {
        let dir = temp_dir();
        let script = write_script(
            &dir,
            "flood.ps1",
            r#"
param([string]$Stream, [int]$Blocks)
$target = if ($Stream -eq 'out') { [Console]::OpenStandardOutput() } else { [Console]::OpenStandardError() }
$buffer = New-Object byte[] 65536
for ($i = 0; $i -lt $Blocks; $i++) {
    try { $target.Write($buffer, 0, $buffer.Length); $target.Flush() } catch { break }
}
"#,
        );
        for (stream, blocks) in [("out", 520), ("err", 70)] {
            let command = powershell(&["-File", script.to_str().unwrap(), stream, &blocks.to_string()]);
            let error = run(command, &[], Duration::from_secs(30), &|| false, false).unwrap_err();
            assert!(error.to_string().contains("size limit"), "{stream}: {error}");
        }
        let _ = fs::remove_dir_all(dir);
    }

    #[test]
    fn exit_code_and_both_outputs_are_returned_whole() {
        let dir = temp_dir();
        let script = write_script(
            &dir,
            "outputs.ps1",
            r#"
$out = [Console]::OpenStandardOutput()
$bytes = [Text.Encoding]::ASCII.GetBytes(('A' * 70000))
$out.Write($bytes, 0, $bytes.Length)
$out.Flush()
$err = [Console]::OpenStandardError()
$bytes = [Text.Encoding]::ASCII.GetBytes(('B' * 70000))
$err.Write($bytes, 0, $bytes.Length)
$err.Flush()
exit 7
"#,
        );
        let command = powershell(&["-File", script.to_str().unwrap()]);
        let completed = run(command, &[], Duration::from_secs(30), &|| false, false)
            .unwrap()
            .expect("the command finishes");
        assert_eq!(completed.code, 7);
        assert_eq!(completed.stdout.len(), 70000);
        assert_eq!(completed.stderr.len(), 70000);
        assert!(completed.stdout.iter().all(|byte| *byte == b'A'));
        assert!(completed.stderr.iter().all(|byte| *byte == b'B'));
        let _ = fs::remove_dir_all(dir);
    }
}
