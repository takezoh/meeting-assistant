//! The LaunchAgent that starts the runner: its property list, and loading or unloading it.

use std::fs;
use std::process::{Command, Output};
use std::thread;
use std::time::Duration;

use crate::config::home;
use crate::error::{Context, Error, Result};
use crate::files::{self, parent};
use crate::stages::join;

use super::uid;

pub const LABEL: &str = "local.meeting-minutes-runner";
/// Catches what `WatchPaths` misses; see the ADR.
pub const INTERVAL_SEC: u32 = 600;

pub fn plist_path() -> String {
    join(&home(), &format!("Library/LaunchAgents/{LABEL}.plist"))
}

/// The property list. Login Items shows the agent under the name of its first program argument.
pub fn property_list(program: &[String], recordings: &str, log_dir: &str, path_env: &str) -> String {
    let log = escape(&join(log_dir, "launchd.log"));
    let program: String = program
        .iter()
        .map(|part| format!("    <string>{}</string>\n", escape(part)))
        .collect();
    format!(
        r#"<?xml version="1.0" encoding="UTF-8"?>
<!DOCTYPE plist PUBLIC "-//Apple//DTD PLIST 1.0//EN" "http://www.apple.com/DTDs/PropertyList-1.0.dtd">
<plist version="1.0">
<dict>
  <key>EnvironmentVariables</key>
  <dict>
    <key>PATH</key>
    <string>{path}</string>
  </dict>
  <key>Label</key>
  <string>{label}</string>
  <key>ProgramArguments</key>
  <array>
{program}  </array>
  <key>RunAtLoad</key>
  <true/>
  <key>StandardErrorPath</key>
  <string>{log}</string>
  <key>StandardOutPath</key>
  <string>{log}</string>
  <key>StartInterval</key>
  <integer>{interval}</integer>
  <key>WatchPaths</key>
  <array>
    <string>{recordings}</string>
  </array>
</dict>
</plist>
"#,
        path = escape(path_env),
        label = LABEL,
        interval = INTERVAL_SEC,
        recordings = escape(recordings),
    )
}

fn escape(text: &str) -> String {
    text.replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
        .replace('"', "&quot;")
        .replace('\'', "&apos;")
}

fn domain() -> String {
    format!("gui/{}", uid())
}

fn launchctl(args: &[&str]) -> Result<Output> {
    Command::new("/bin/launchctl")
        .args(args)
        .output()
        .context(|| format!("running launchctl {}", args.join(" ")))
}

/// Writes the property list and loads it, replacing a loaded agent. A run that the old agent started is ended.
pub fn install(content: &str, log_dir: &str) -> Result<String> {
    let path = plist_path();
    fs::create_dir_all(log_dir).context(|| format!("making {log_dir}"))?;
    fs::create_dir_all(parent(&path)).context(|| format!("making the folder of {path}"))?;
    let _ = launchctl(&["bootout", &format!("{}/{LABEL}", domain())]);
    files::write_atomically(&path, content)?;
    // A bootstrap right after a bootout can fail while launchd is still removing the old job.
    let mut last = String::new();
    for attempt in 0..5 {
        if attempt > 0 {
            thread::sleep(Duration::from_secs(1));
        }
        let done = launchctl(&["bootstrap", &domain(), &path])?;
        if done.status.success() {
            return Ok(path);
        }
        last = String::from_utf8_lossy(&done.stderr).trim().to_string();
    }
    Err(Error::new(format!("launchctl bootstrap {path} failed: {last}")))
}

/// Unloads the agent and removes its property list; false when it was not installed.
pub fn uninstall() -> Result<bool> {
    let path = plist_path();
    let _ = launchctl(&["bootout", &format!("{}/{LABEL}", domain())]);
    match fs::remove_file(&path) {
        Ok(()) => Ok(true),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(false),
        Err(error) => Err(Error::new(format!("removing {path}: {error}"))),
    }
}

pub fn loaded() -> bool {
    launchctl(&["print", &format!("{}/{LABEL}", domain())]).is_ok_and(|done| done.status.success())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_agent_starts_the_installed_program_watches_the_folder_and_starts_every_ten_minutes() {
        let program = ["/a b/bin/meeting-minutes-runner".to_string(), "run".to_string()];
        let content = property_list(&program, "/rec & co", "/logs", "/bin");
        assert!(content.contains("<string>/a b/bin/meeting-minutes-runner</string>\n    <string>run</string>"));
        assert!(content.contains("<key>WatchPaths</key>\n  <array>\n    <string>/rec &amp; co</string>"));
        assert!(content.contains("<key>StartInterval</key>\n  <integer>600</integer>"));
        assert!(content.contains("<key>RunAtLoad</key>\n  <true/>"));
        assert!(content.contains("<string>local.meeting-minutes-runner</string>"));
        assert!(content.contains("<string>/logs/launchd.log</string>"));
    }
}
