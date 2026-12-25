//! Bounded processing commands and the OS sandbox for custom executables.

use std::fs;
use std::io::{self, Read, Write};
use std::os::fd::{AsRawFd, RawFd};
use std::os::unix::process::{CommandExt, ExitStatusExt};
use std::path::PathBuf;
use std::process::{Child, Command, ExitStatus, Stdio};
use std::thread;
use std::time::{Duration, Instant};

use crate::error::{Context, Error, Result};
use crate::platform::ReadGrant;
use crate::protocol::{MAX_ARTIFACT, MAX_JSON};

use super::PATH;

const MAX_LOG: u64 = 4 * 1024 * 1024;
const POLL: Duration = Duration::from_millis(20);

pub struct Completed {
    pub code: i32,
    pub stdout: Vec<u8>,
    pub stderr: Vec<u8>,
}

/// Starts the command in a session of its own, so that its whole process group can be stopped.
pub fn in_own_session(command: &mut Command) {
    // SAFETY: setsid is async-signal-safe and touches no memory of the parent.
    unsafe {
        command.pre_exec(|| {
            if libc::setsid() == -1 {
                Err(io::Error::last_os_error())
            } else {
                Ok(())
            }
        });
    }
}

/// Waits up to `timeout` for the child to exit; None when it still runs.
fn wait_for(child: &mut Child, timeout: Duration) -> Result<Option<ExitStatus>> {
    let deadline = Instant::now() + timeout;
    loop {
        if let Some(status) = child.try_wait().context(|| "waiting for a child process".into())? {
            return Ok(Some(status));
        }
        let now = Instant::now();
        if now >= deadline {
            return Ok(None);
        }
        thread::sleep((deadline - now).min(Duration::from_millis(100)));
    }
}

/// Stops a child started in its own session, with SIGTERM and then SIGKILL, and reaps it.
///
/// The group is signalled only while its leader has not been reaped, so its ID cannot belong to anyone else.
pub fn stop_group(child: &mut Child) {
    let Ok(group) = libc::pid_t::try_from(child.id()) else {
        return;
    };
    for (signal, wait_sec) in [(libc::SIGTERM, 30), (libc::SIGKILL, 10)] {
        // SAFETY: killpg only sends a signal.
        if unsafe { libc::killpg(group, signal) } == -1
            && io::Error::last_os_error().raw_os_error() == Some(libc::ESRCH)
        {
            let _ = child.try_wait();
            return;
        }
        if matches!(wait_for(child, Duration::from_secs(wait_sec)), Ok(Some(_))) {
            return;
        }
    }
}

/// The processes still in the group of a leader that has exited and been reaped, from (pid, pgid) rows.
///
/// A group's ID cannot be given to a new process while the group has members, so the members found are the
/// leader's. If a process with the leader's ID exists, the ID has been reused and nothing is returned.
pub fn group_leftovers(rows: &[(i32, i32)], leader: i32) -> Vec<i32> {
    if rows.iter().any(|(pid, _)| *pid == leader) {
        return Vec::new();
    }
    rows.iter()
        .filter(|(_, pgid)| *pgid == leader)
        .map(|(pid, _)| *pid)
        .collect()
}

/// Kills what is left of a reaped leader's group, such as commands it started in the background.
///
/// Each member is signalled by its own ID rather than the group's, so that a reused group ID is never hit.
/// A process that left the group (setsid) is not found; it is still inside stage 2's sandbox.
pub fn end_group(leader: u32) {
    let Ok(leader) = i32::try_from(leader) else { return };
    for _ in 0..3 {
        let Ok(listed) = Command::new("/bin/ps")
            .args(["-axo", "pid=,pgid="])
            .stderr(Stdio::null())
            .output()
        else {
            return;
        };
        let rows: Vec<(i32, i32)> = String::from_utf8_lossy(&listed.stdout)
            .lines()
            .filter_map(|line| {
                let mut parts = line.split_whitespace();
                let row = (parts.next()?.parse().ok()?, parts.next()?.parse().ok()?);
                parts.next().is_none().then_some(row)
            })
            .collect();
        let leftovers = group_leftovers(&rows, leader);
        if leftovers.is_empty() {
            return;
        }
        for pid in leftovers {
            // SAFETY: kill only sends a signal; a process that is gone or not ours is skipped by the kernel.
            unsafe {
                libc::kill(pid, libc::SIGKILL);
            }
        }
        thread::sleep(Duration::from_millis(200));
    }
}

/// What a command printed and its exit code, negative for a signal.
pub struct Finished {
    pub code: i32,
    pub stdout: String,
    pub stderr: String,
}

/// Runs a command to its end and collects what it printed; after `timeout` it is killed and an error returned.
pub fn run_within(mut command: Command, timeout: Duration) -> Result<Finished> {
    let program = command.get_program().to_string_lossy().into_owned();
    let mut child = command
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .context(|| format!("starting {program}"))?;
    let reader = |pipe: Option<Box<dyn Read + Send>>| {
        thread::spawn(move || {
            let mut bytes = Vec::new();
            if let Some(mut pipe) = pipe {
                let _ = pipe.read_to_end(&mut bytes);
            }
            String::from_utf8_lossy(&bytes).into_owned()
        })
    };
    let stdout = reader(child.stdout.take().map(|p| Box::new(p) as Box<dyn Read + Send>));
    let stderr = reader(child.stderr.take().map(|p| Box::new(p) as Box<dyn Read + Send>));
    let Some(status) = wait_for(&mut child, timeout)? else {
        let _ = child.kill();
        let _ = child.wait();
        return Err(Error::new(format!(
            "{program} did not finish within {} s",
            timeout.as_secs()
        )));
    };
    Ok(Finished {
        code: exit_code(status),
        stdout: stdout.join().unwrap_or_default(),
        stderr: stderr.join().unwrap_or_default(),
    })
}

pub(crate) fn exit_code(status: ExitStatus) -> i32 {
    status
        .code()
        .or_else(|| status.signal().map(|signal| -signal))
        .unwrap_or(-1)
}

fn nonblocking(fd: RawFd) -> io::Result<()> {
    // SAFETY: fcntl reads and adjusts flags on a descriptor owned by the caller.
    let flags = unsafe { libc::fcntl(fd, libc::F_GETFL) };
    if flags == -1 || unsafe { libc::fcntl(fd, libc::F_SETFL, flags | libc::O_NONBLOCK) } == -1 {
        Err(io::Error::last_os_error())
    } else {
        Ok(())
    }
}

fn capture(pipe: &mut impl Read, bytes: &mut Vec<u8>, max: u64) -> Result<()> {
    let mut buffer = [0; 16 * 1024];
    loop {
        match pipe.read(&mut buffer) {
            Ok(0) => return Ok(()),
            Ok(count) if bytes.len() as u64 + count as u64 <= max => bytes.extend_from_slice(&buffer[..count]),
            Ok(_) => {
                return Err(Error::new(
                    "processing command exceeded the stdout or stderr size limit",
                ));
            }
            Err(error) if error.kind() == io::ErrorKind::WouldBlock => return Ok(()),
            Err(error) if error.kind() == io::ErrorKind::Interrupted => {}
            Err(error) => return Err(error.into()),
        }
    }
}

/// None is the recording pause. Nonblocking pipes also bound the wait for descendants holding a descriptor.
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
    if input.len() as u64 > MAX_JSON {
        return Err(Error::new("processing input exceeds the size limit"));
    }
    if input.is_empty() {
        command.stdin(Stdio::null());
    } else {
        command.stdin(Stdio::piped());
    }
    command.stdout(Stdio::piped()).stderr(Stdio::piped());
    in_own_session(&mut command);
    if limit_files {
        // SAFETY: this pre-exec hook only adjusts this child's file-size limit with setrlimit.
        unsafe {
            command.pre_exec(|| {
                let mut limit = libc::rlimit {
                    rlim_cur: 0,
                    rlim_max: 0,
                };
                if libc::getrlimit(libc::RLIMIT_FSIZE, &mut limit) == -1 {
                    return Err(io::Error::last_os_error());
                }
                limit.rlim_cur = limit.rlim_cur.min(MAX_ARTIFACT as libc::rlim_t);
                limit.rlim_max = limit.rlim_max.min(MAX_ARTIFACT as libc::rlim_t);
                if libc::setrlimit(libc::RLIMIT_FSIZE, &limit) == -1 {
                    return Err(io::Error::last_os_error());
                }
                Ok(())
            });
        }
    }
    let program = command.get_program().to_string_lossy().into_owned();
    let mut child = command.spawn().context(|| format!("starting {program}"))?;
    let leader = child.id();
    let mut stdin = child.stdin.take();
    let mut stdout = child.stdout.take().expect("piped stdout");
    let mut stderr = child.stderr.take().expect("piped stderr");
    let mut output = Vec::new();
    let mut errors = Vec::new();
    let started = Instant::now();
    let mut last_pause_check = started;
    let waited = (|| -> Result<_> {
        if let Some(pipe) = &stdin {
            nonblocking(pipe.as_raw_fd())?;
        }
        nonblocking(stdout.as_raw_fd())?;
        nonblocking(stderr.as_raw_fd())?;
        let mut remaining = input;
        loop {
            if let Some(pipe) = &mut stdin {
                match pipe.write(remaining) {
                    Ok(written) => remaining = &remaining[written..],
                    Err(error) if error.kind() == io::ErrorKind::BrokenPipe => remaining = &[],
                    Err(error) if matches!(error.kind(), io::ErrorKind::WouldBlock | io::ErrorKind::Interrupted) => {}
                    Err(error) => return Err(error.into()),
                }
                if remaining.is_empty() {
                    stdin.take();
                }
            }
            capture(&mut stdout, &mut output, MAX_JSON)?;
            capture(&mut stderr, &mut errors, MAX_LOG)?;
            if let Some(status) = child.try_wait()? {
                return Ok(Some(status));
            }
            if started.elapsed() >= timeout {
                return Err(Error::new(format!(
                    "{program} did not finish within {} s",
                    timeout.as_secs()
                )));
            }
            if last_pause_check.elapsed() >= Duration::from_secs(1) {
                if should_stop() {
                    return Ok(None);
                }
                last_pause_check = Instant::now();
            }
            thread::sleep(POLL);
        }
    })();
    if !matches!(waited, Ok(Some(_))) {
        stop_group(&mut child);
    }
    end_group(leader);
    let Some(status) = waited? else {
        return Ok(None);
    };
    capture(&mut stdout, &mut output, MAX_JSON)?;
    capture(&mut stderr, &mut errors, MAX_LOG)?;
    Ok(Some(Completed {
        code: exit_code(status),
        stdout: output,
        stderr: errors,
    }))
}

pub fn custom(
    executable: &str,
    inputs: &[&str],
    read_dir: Option<&str>,
    output: Option<&str>,
    extra_read: &[ReadGrant],
    network: bool,
) -> Result<Command> {
    let canonical = fs::canonicalize(executable).context(|| format!("finding processing script {executable}"))?;
    let script = canonical
        .to_str()
        .ok_or_else(|| Error::new("processing script path must be UTF-8"))?;
    let metadata = fs::metadata(script)?;
    use std::os::unix::fs::PermissionsExt;
    if !metadata.is_file() || metadata.permissions().mode() & 0o111 == 0 {
        return Err(Error::new(format!(
            "processing script is not an executable regular file: {executable}"
        )));
    }
    let mut command = sandbox(script, inputs, read_dir, output, extra_read, network)?;
    command
        .env_clear()
        .env("PATH", PATH)
        .env("LANG", "C.UTF-8")
        .env("PYTHONDONTWRITEBYTECODE", "1")
        .env("PYTHONUTF8", "1");
    if let Some(output) = output {
        command.env("TMPDIR", output);
    }
    Ok(command)
}

/// Canonical paths of the user-selected read grants, with whether each is a directory.
fn checked_grants(extra_read: &[ReadGrant], output: Option<&str>) -> Result<Vec<(bool, PathBuf)>> {
    let output = match output {
        Some(output) => Some(fs::canonicalize(output).context(|| format!("finding processing output {output}"))?),
        None => None,
    };
    let mut grants = Vec::new();
    for grant in extra_read {
        let (path, directory) = match grant {
            ReadGrant::File(path) => (path, false),
            ReadGrant::Directory(path) => (path, true),
        };
        let canonical = fs::canonicalize(path).context(|| format!("finding read grant {}", path.display()))?;
        let text = canonical
            .to_str()
            .ok_or_else(|| Error::new("read grant path must be UTF-8"))?;
        if text.chars().any(char::is_control) {
            return Err(Error::new("read grant path must not contain control characters"));
        }
        let metadata = fs::metadata(&canonical)?;
        if directory && !metadata.is_dir() {
            return Err(Error::new(format!("read grant {text} is not a directory")));
        }
        if !directory && !metadata.is_file() {
            return Err(Error::new(format!("read grant {text} is not a regular file")));
        }
        if super::unsafe_read_root(&canonical) {
            return Err(Error::new(format!(
                "read grant {text} overlaps a system or device root"
            )));
        }
        if let Some(output) = &output
            && super::read_grants_overlap(&canonical, output)
        {
            return Err(Error::new(format!(
                "read grant {text} overlaps the writable processing output"
            )));
        }
        grants.push((directory, canonical));
    }
    Ok(grants)
}

#[cfg(target_os = "linux")]
fn sandbox(
    script: &str,
    inputs: &[&str],
    read_dir: Option<&str>,
    output: Option<&str>,
    extra_read: &[ReadGrant],
    network: bool,
) -> Result<Command> {
    let grants = checked_grants(extra_read, output)?;
    let mut command = Command::new("/usr/bin/bwrap");
    command.args(["--unshare-user", "--unshare-pid", "--unshare-ipc", "--unshare-uts"]);
    if !network {
        command.arg("--unshare-net");
    }
    command.args([
        "--disable-userns",
        "--cap-drop",
        "ALL",
        "--die-with-parent",
        "--dev",
        "/dev",
    ]);
    for directory in ["/usr/bin", "/usr/lib", "/usr/lib64", "/bin", "/lib", "/lib64"] {
        command.args(["--ro-bind-try", directory, directory]);
    }
    if network {
        for path in [
            "/etc/resolv.conf",
            "/etc/hosts",
            "/etc/nsswitch.conf",
            "/etc/ssl",
            "/etc/ca-certificates",
            "/etc/pki",
        ] {
            command.args(["--ro-bind-try", path, path]);
        }
    }
    for input in std::iter::once(script).chain(inputs.iter().copied()).chain(read_dir) {
        command.args(["--ro-bind", input, input]);
    }
    for (_, path) in &grants {
        let path = path
            .to_str()
            .ok_or_else(|| Error::new("read grant path must be UTF-8"))?;
        if std::iter::once(script)
            .chain(inputs.iter().copied())
            .chain(read_dir)
            .any(|mounted| mounted == path)
        {
            continue;
        }
        command.args(["--ro-bind", path, path]);
    }
    if let Some(output) = output {
        command.args(["--bind", output, output]);
    }
    command.args(["--chdir", read_dir.or(output).unwrap_or("/"), "--", script]);
    Ok(command)
}

#[cfg(target_os = "macos")]
fn sandbox(
    script: &str,
    inputs: &[&str],
    read_dir: Option<&str>,
    output: Option<&str>,
    extra_read: &[ReadGrant],
    network: bool,
) -> Result<Command> {
    let grants = checked_grants(extra_read, output)?;
    // The policy's quoted strings use JSON escaping. Paths with control characters are refused.
    fn path_rule(kind: &str, path: &str) -> Result<String> {
        if path.chars().any(char::is_control) {
            return Err(Error::new("control character in sandbox path"));
        }
        let path = fs::canonicalize(path)?;
        let path = path.to_str().ok_or_else(|| Error::new("sandbox path must be UTF-8"))?;
        Ok(format!("({kind} {})", serde_json::to_string(path)?))
    }

    let mut profile = String::from(
        "(version 1) (deny default) (allow process-exec process-fork sysctl-read mach-timebase-info) \
         (allow file-read-metadata) \
         (allow file-read* (subpath \"/System\") (subpath \"/usr/lib\") (subpath \"/usr/bin\") \
           (subpath \"/usr/libexec\") (subpath \"/bin\") (subpath \"/opt/homebrew/bin\") \
           (subpath \"/opt/homebrew/lib\") (subpath \"/opt/homebrew/Cellar\") \
           (subpath \"/Library/Apple/usr\") (subpath \"/Library/Developer/CommandLineTools\") \
           (subpath \"/Applications/Xcode.app/Contents/Developer\") (literal \"/private/var/db/xcode_select_link\") \
           (literal \"/dev/null\") (literal \"/dev/urandom\") (literal \"/dev/random\"))",
    );
    for input in std::iter::once(script).chain(inputs.iter().copied()) {
        profile.push_str(&format!("(allow file-read* {})", path_rule("literal", input)?));
    }
    if let Some(directory) = read_dir {
        profile.push_str(&format!("(allow file-read* {})", path_rule("subpath", directory)?));
    }
    for (directory, path) in &grants {
        let path = path
            .to_str()
            .ok_or_else(|| Error::new("read grant path must be UTF-8"))?;
        let kind = if *directory { "subpath" } else { "literal" };
        profile.push_str(&format!("(allow file-read* {})", path_rule(kind, path)?));
    }
    if let Some(output) = output {
        profile.push_str(&format!(
            "(allow file-read* file-write* {})",
            path_rule("subpath", output)?
        ));
    }
    if network {
        profile.push_str(
            " (allow network-outbound) (allow system-socket) \
             (allow mach-lookup (global-name \"com.apple.dnssd.service\" \"com.apple.trustd\" \"com.apple.SystemConfiguration.configd\")) \
             (allow file-read* (literal \"/private/etc/hosts\") (literal \"/private/etc/resolv.conf\") \
               (literal \"/private/var/run/resolv.conf\") (subpath \"/private/etc/ssl\"))",
        );
    }
    profile.push_str("(allow file-write-data (literal \"/dev/null\"))");
    let mut command = Command::new("/usr/bin/sandbox-exec");
    command
        .args(["-p", &profile, script])
        .current_dir(read_dir.or(output).unwrap_or("/"));
    Ok(command)
}

#[cfg(not(any(target_os = "linux", target_os = "macos")))]
fn sandbox(_: &str, _: &[&str], _: Option<&str>, _: Option<&str>, _: &[ReadGrant], _: bool) -> Result<Command> {
    Err(Error::new("custom processing requires an OS sandbox"))
}

#[cfg(unix)]
#[cfg(test)]
mod tests {
    use std::fs;
    use std::os::unix::fs::PermissionsExt;

    use super::*;
    use crate::files::unique_name;

    #[test]
    fn custom_network_switch_keeps_offline_defaults_and_opts_in_when_requested() {
        let root = std::env::temp_dir().join(unique_name("mmr-network-"));
        fs::create_dir_all(&root).unwrap();
        let script = root.join("script");
        fs::write(&script, b"#!/bin/sh\nexit 0\n").unwrap();
        fs::set_permissions(&script, fs::Permissions::from_mode(0o700)).unwrap();
        let scratch = root.join("scratch");
        fs::create_dir(&scratch).unwrap();
        let script_text = script.to_string_lossy().into_owned();
        let scratch_text = scratch.to_string_lossy().into_owned();
        let offline = custom(&script_text, &[], None, Some(&scratch_text), &[], false).unwrap();
        let online = custom(&script_text, &[], None, Some(&scratch_text), &[], true).unwrap();
        let args = |command: &Command| -> Vec<String> {
            command
                .get_args()
                .map(|arg| arg.to_string_lossy().into_owned())
                .collect()
        };
        #[cfg(target_os = "linux")]
        {
            let offline = args(&offline);
            let online = args(&online);
            assert!(offline.iter().any(|arg| arg == "--unshare-net"), "{offline:?}");
            assert!(!online.iter().any(|arg| arg == "--unshare-net"), "{online:?}");
            for path in ["/etc/resolv.conf", "/etc/hosts", "/etc/nsswitch.conf", "/etc/ssl"] {
                assert!(
                    online
                        .windows(3)
                        .any(|window| window[0] == "--ro-bind-try" && window[1] == path && window[2] == path),
                    "{online:?}"
                );
            }
        }
        #[cfg(target_os = "macos")]
        {
            let offline = args(&offline).join(" ");
            let online = args(&online).join(" ");
            assert!(!offline.contains("network-outbound"), "{offline}");
            assert!(online.contains("network-outbound"), "{online}");
            assert!(online.contains("com.apple.dnssd.service"), "{online}");
            assert!(online.contains("/private/etc/resolv.conf"), "{online}");
        }
        let _ = args;
        fs::remove_dir_all(root).unwrap();
    }
}
