//! The bundled minutes program run on its own, as the runner runs it: a generate request on standard input, the plan
//! file in `MMR_MINUTES_PLAN`, one response on standard output. `cmd.exe` stands in for Claude and prints its result.
#![cfg(windows)]

use std::fs;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

use serde_json::{Value, json};

struct Attempt {
    root: PathBuf,
}

impl Attempt {
    fn new(name: &str) -> Attempt {
        let root = std::env::temp_dir().join(format!("mmr-minutes-{name}-{}", std::process::id()));
        let _ = fs::remove_dir_all(&root);
        for folder in ["generator", "output", "claude", "claude-tmp"] {
            fs::create_dir_all(root.join(folder)).unwrap();
        }
        Attempt { root }
    }

    fn path(&self, name: &str) -> String {
        self.root.join(name).to_string_lossy().into_owned()
    }

    /// Writes the plan with a stand-in Claude that prints `result` and exits with `exit`.
    fn plan(&self, result: &Value, exit: i32) -> String {
        let system = std::env::var("SystemRoot").unwrap_or_else(|_| r"C:\Windows".into());
        let cmd = Path::new(&system)
            .join(r"System32\cmd.exe")
            .to_string_lossy()
            .into_owned();
        let result_file = self.path("claude-result.json");
        fs::write(&result_file, result.to_string()).unwrap();
        let exit = exit.to_string();
        let plan = json!({
            "argv": [cmd, "/d", "/c", "type", result_file, "&", "exit", "/b", exit],
            "settings_file": self.path("claude-settings.json"),
            "mcp_config": self.path("stage2-mcp.json"),
            "generator_dir": self.path("generator"),
            "working_dir": self.path("claude"),
            "temp_dir": self.path("claude-tmp"),
            "expected_report": self.path(r"generator\report.html"),
            "media_type": "text/html",
            "broker_failure": self.path("stage2-broker-failure.txt"),
        });
        let file = self.path("minutes-plan.json");
        fs::write(&file, plan.to_string()).unwrap();
        file
    }

    fn run(&self, plan: &str) -> (i32, Value) {
        let request = json!({
            "version": 1, "stage": "generate", "settings": {},
            "meeting": {"id": "m", "started_at": "2026-01-15T10:00:00+09:00", "ended_at": "2026-01-15T10:30:00+09:00",
                        "duration_ms": 1_800_000, "recording_filename": "2026-01-15_10-00-00_GoogleMeet.mp4"},
            "transcript": {"path": self.path("transcript.json"), "language": "ja"},
            "frames": [], "generator_dir": self.path("generator"), "output_dir": self.path("output"),
        });
        let mut child = Command::new(env!("CARGO_BIN_EXE_meeting-minutes"))
            .env("MMR_MINUTES_PLAN", plan)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap();
        child
            .stdin
            .take()
            .unwrap()
            .write_all(request.to_string().as_bytes())
            .unwrap();
        let output = child.wait_with_output().unwrap();
        let response: Value = serde_json::from_slice(&output.stdout)
            .unwrap_or_else(|_| panic!("no JSON response: {}", String::from_utf8_lossy(&output.stderr)));
        (output.status.code().unwrap(), response)
    }
}

impl Drop for Attempt {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.root);
    }
}

#[test]
fn the_report_claude_left_is_copied_into_the_output_folder() {
    let attempt = Attempt::new("ok");
    fs::write(attempt.path(r"generator\report.html"), "<html>minutes</html>").unwrap();
    let plan = attempt.plan(
        &json!({"subtype": "success", "is_error": false, "total_cost_usd": 0.5}),
        0,
    );
    let (code, response) = attempt.run(&plan);
    assert_eq!(code, 0, "{response}");
    assert_eq!(response["stage"], "generate");
    assert_eq!(
        response["result"]["artifact"],
        json!({"path": "report.html", "media_type": "text/html"})
    );
    assert_eq!(
        fs::read_to_string(attempt.path(r"output\report.html")).unwrap(),
        "<html>minutes</html>"
    );
}

#[test]
fn a_failure_the_broker_recorded_refuses_the_attempt() {
    // Also when Claude itself failed: the broker's failure wins over a retryable Claude failure.
    for (result, exit) in [
        (json!({"subtype": "success"}), 0),
        (json!({"subtype": "error_during_execution"}), 1),
    ] {
        let attempt = Attempt::new("broker");
        fs::write(attempt.path(r"generator\report.html"), "<html>minutes</html>").unwrap();
        fs::write(attempt.path("stage2-broker-failure.txt"), "generator link scan failed").unwrap();
        let plan = attempt.plan(&result, exit);
        let (code, response) = attempt.run(&plan);
        assert_eq!(code, 1, "{response}");
        assert_eq!(response["error"]["code"], "generation_failed");
        assert_eq!(response["error"]["retryable"], false);
        assert!(
            response["error"]["message"]
                .as_str()
                .unwrap()
                .contains("broker stopped"),
            "{response}"
        );
        assert!(!Path::new(&attempt.path(r"output\report.html")).exists());
    }
}

#[test]
fn an_executable_left_in_the_generator_folder_refuses_the_attempt() {
    let attempt = Attempt::new("scan");
    fs::write(attempt.path(r"generator\report.html"), "<html>minutes</html>").unwrap();
    fs::write(attempt.path(r"generator\run.cmd"), "echo hi").unwrap();
    let plan = attempt.plan(&json!({"subtype": "success"}), 0);
    let (code, response) = attempt.run(&plan);
    assert_eq!(code, 1, "{response}");
    assert_eq!(response["error"]["retryable"], false);
    assert!(
        response["error"]["message"].as_str().unwrap().contains("not safe"),
        "{response}"
    );
    assert!(!Path::new(&attempt.path(r"output\report.html")).exists());
}

#[test]
fn running_out_of_budget_is_reported_and_not_retried() {
    let attempt = Attempt::new("budget");
    let plan = attempt.plan(&json!({"subtype": "error_max_budget_usd"}), 1);
    let (code, response) = attempt.run(&plan);
    assert_eq!(code, 1, "{response}");
    assert_eq!(response["error"]["code"], "budget_exceeded");
    assert_eq!(response["error"]["retryable"], false);
}

#[test]
fn a_request_without_a_plan_is_refused() {
    let output = Command::new(env!("CARGO_BIN_EXE_meeting-minutes"))
        .env_remove("MMR_MINUTES_PLAN")
        .stdin(Stdio::null())
        .output()
        .unwrap();
    assert_eq!(output.status.code(), Some(1));
    let response: Value = serde_json::from_slice(&output.stdout).unwrap();
    assert_eq!(response["error"]["code"], "invalid_request");
}
