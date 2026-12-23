//! Starts the built program with `--show-paths`, as another program would.

use std::path::{Path, PathBuf};
use std::process::{Command, Output, Stdio};

const PROGRAM: &str = env!("CARGO_BIN_EXE_meeting-assistant");

fn run_show_paths(config_path: &Path) -> Output {
    Command::new(PROGRAM)
        .arg("--show-paths")
        .arg("--config")
        .arg(config_path)
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .output()
        .expect("the built program starts")
}

fn json_line(output: &Output) -> serde_json::Value {
    let stdout = std::str::from_utf8(&output.stdout).expect("standard output is UTF-8");
    assert_eq!(
        stdout.matches('\n').count(),
        1,
        "one line on standard output: {stdout:?}"
    );
    assert!(stdout.ends_with('\n'), "{stdout:?}");
    assert!(stdout.starts_with(r#"{"version":1,"recordings":"#), "{stdout}");
    serde_json::from_str(stdout.trim_end_matches('\n')).expect("standard output is JSON")
}

fn default_recordings_folder() -> PathBuf {
    let folder = dirs::video_dir().unwrap_or_default().join("MeetingAssistant");
    if folder.is_absolute() {
        folder
    } else {
        std::env::current_dir().unwrap().join(folder)
    }
}

#[test]
fn reports_the_configured_recordings_folder_as_one_json_line() {
    let root = tempfile::tempdir().unwrap();
    let recordings = root.path().join("recordings");
    let config = root.path().join("config.toml");
    let text = format!("version = 1\noutput_directory = '{}'\n", recordings.display());
    std::fs::write(&config, &text).unwrap();

    let output = run_show_paths(&config);

    assert!(
        output.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    assert!(
        output.stderr.is_empty(),
        "stderr: {:?}",
        String::from_utf8_lossy(&output.stderr)
    );
    let report = json_line(&output);
    assert_eq!(report["version"], 1);
    assert_eq!(report["recordings"], recordings.to_string_lossy().as_ref());
    assert_eq!(
        std::fs::read_to_string(&config).unwrap(),
        text,
        "the settings file is not rewritten"
    );
    assert!(!recordings.exists(), "the recordings folder is not created");
    assert!(!root.path().join("logs").exists(), "no log is opened");
}

#[test]
fn a_missing_settings_file_reports_the_default_folder_and_is_not_created() {
    let root = tempfile::tempdir().unwrap();
    let config = root.path().join("nested").join("config.toml");

    let output = run_show_paths(&config);

    assert!(
        output.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    let report = json_line(&output);
    assert_eq!(report["version"], 1);
    assert_eq!(
        report["recordings"],
        default_recordings_folder().to_string_lossy().as_ref()
    );
    assert!(!config.exists(), "the settings file is not created");
    assert!(!root.path().join("nested").exists(), "no folders are created");
    assert!(!root.path().join("logs").exists(), "no log is opened");
}

#[test]
fn an_invalid_settings_file_fails_with_one_line_on_stderr_and_nothing_on_stdout() {
    let root = tempfile::tempdir().unwrap();
    let config = root.path().join("config.toml");
    let text = "version = 1\nend_grace_seconds = -1\n";
    std::fs::write(&config, text).unwrap();

    let output = run_show_paths(&config);

    assert_eq!(output.status.code(), Some(1));
    assert!(
        output.stdout.is_empty(),
        "standard output: {:?}",
        String::from_utf8_lossy(&output.stdout)
    );
    let stderr = std::str::from_utf8(&output.stderr).unwrap();
    assert!(stderr.ends_with('\n'), "{stderr:?}");
    let line = stderr.trim_end_matches(['\r', '\n']);
    assert!(!line.is_empty(), "standard error names the failure");
    assert!(!line.contains('\n') && !line.contains('\r'), "one line: {stderr:?}");
    assert_eq!(
        std::fs::read_to_string(&config).unwrap(),
        text,
        "the settings file is not changed"
    );
    assert!(!root.path().join("logs").exists(), "no log is opened");
}
