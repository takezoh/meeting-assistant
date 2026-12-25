//! The bundled minutes program on Windows: the generate stage of the stage protocol, run as a program of its own.
//!
//! The runner prepares the generator folder, the confined lane and a plan (Claude's arguments and folders, the MCP
//! config and the broker context), writes the plan to a file outside the generator folder and starts this program
//! with the generate request on standard input and the plan's path in [`PLAN_ENV`]. This program:
//!
//! - runs Claude as the plan says, with no Bash or PowerShell tool; Claude's one tool is served by
//!   `meeting-minutes broker`, which runs the skill's helpers in the AppContainer;
//! - refuses the attempt when the broker recorded a fatal failure or the generator folder holds a link, a reparse
//!   point or an executable or script file;
//! - copies the report into `output_dir` without following links and answers with `result.artifact`.
//!
//! Claude's result JSON goes to standard error, where the runner reads its cost. The runner then checks the
//! artifact as it checks any generate stage's. On macOS and Linux the bundled minutes program is the skill's
//! `processing/generate.py`.

use std::ffi::OsString;
use std::io::{self, Read, Write};
use std::process::ExitCode;

use serde_json::{Value, json};

/// The environment variable that names the plan file of one generate call.
pub const PLAN_ENV: &str = "MMR_MINUTES_PLAN";

/// A stage failure as the protocol reports it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StageError {
    pub code: &'static str,
    pub message: String,
    pub retryable: bool,
}

impl StageError {
    fn new(code: &'static str, message: impl Into<String>, retryable: bool) -> StageError {
        StageError {
            code,
            message: message.into(),
            retryable,
        }
    }
}

/// The program's command line: no arguments runs one generate call; `broker <context file>` serves Claude's tool.
pub fn main(args: &[OsString]) -> ExitCode {
    match args {
        [] => stage(),
        [command, context] if command == "broker" => broker(&context.to_string_lossy()),
        _ => {
            eprintln!(
                "usage: meeting-minutes                    (a generate request on standard input, the plan in {PLAN_ENV})\n       meeting-minutes broker <context file>"
            );
            ExitCode::from(2)
        }
    }
}

#[cfg(windows)]
fn broker(context: &str) -> ExitCode {
    ExitCode::from(crate::platform::windows::stage2::run_broker(context))
}

#[cfg(not(windows))]
fn broker(_context: &str) -> ExitCode {
    eprintln!("the broker runs on Windows only");
    ExitCode::from(2)
}

fn stage() -> ExitCode {
    let (response, ok) = match run_stage() {
        Ok(result) => (json!({"version": 1, "stage": "generate", "result": result}), true),
        Err(error) => (
            json!({"version": 1, "stage": "generate", "error": {
                "code": error.code, "message": error.message, "retryable": error.retryable
            }}),
            false,
        ),
    };
    let mut stdout = io::stdout().lock();
    if writeln!(stdout, "{response}").and_then(|()| stdout.flush()).is_err() {
        return ExitCode::from(1);
    }
    if ok { ExitCode::SUCCESS } else { ExitCode::from(1) }
}

/// Reads the request and the plan and makes the report.
fn run_stage() -> Result<Value, StageError> {
    let mut input = Vec::new();
    io::stdin()
        .lock()
        .take(crate::protocol::MAX_JSON + 1)
        .read_to_end(&mut input)
        .map_err(|error| StageError::new("invalid_request", format!("reading the request: {error}"), false))?;
    if input.len() as u64 > crate::protocol::MAX_JSON {
        return Err(StageError::new(
            "invalid_request",
            "the request exceeds the size limit",
            false,
        ));
    }
    let output_dir = output_dir(&input)?;
    let plan_file = std::env::var(PLAN_ENV)
        .map_err(|_| StageError::new("invalid_request", format!("{PLAN_ENV} names no plan file"), false))?;
    make_report(&plan_file, &output_dir)
}

/// The request's `output_dir`, after checking that it is a version 1 generate request.
pub fn output_dir(input: &[u8]) -> Result<String, StageError> {
    let request: Value = serde_json::from_slice(input)
        .map_err(|error| StageError::new("invalid_request", format!("the request is not JSON: {error}"), false))?;
    if request["version"] != 1 || request["stage"] != "generate" {
        return Err(StageError::new(
            "invalid_request",
            "expected a version 1 generate request",
            false,
        ));
    }
    let output = request["output_dir"]
        .as_str()
        .filter(|path| std::path::Path::new(path).is_absolute())
        .ok_or_else(|| StageError::new("invalid_request", "output_dir must be an absolute path", false))?;
    Ok(output.to_string())
}

#[cfg(not(windows))]
fn make_report(_plan_file: &str, _output_dir: &str) -> Result<Value, StageError> {
    Err(StageError::new(
        "unsupported",
        "this minutes program runs on Windows; on macOS and Linux the bundled minutes program is processing/generate.py",
        false,
    ))
}

#[cfg(windows)]
fn make_report(plan_file: &str, output_dir: &str) -> Result<Value, StageError> {
    windows::make_report(plan_file, output_dir)
}

/// How Claude's result decides the stage, from its JSON and exit code.
pub fn judge_claude(result: &Value, exit: i32) -> Result<(), StageError> {
    let subtype = result.get("subtype").and_then(Value::as_str);
    if subtype == Some("error_max_budget_usd") {
        return Err(StageError::new(
            "budget_exceeded",
            "Claude reached the configured spending limit",
            false,
        ));
    }
    if exit != 0 || subtype != Some("success") || result.get("is_error") == Some(&Value::Bool(true)) {
        return Err(StageError::new(
            "generation_failed",
            format!("Claude ended with {} (exit {exit})", subtype.unwrap_or("no subtype")),
            true,
        ));
    }
    Ok(())
}

#[cfg(windows)]
mod windows {
    use std::fs;
    use std::io::{Read, Write};
    use std::path::Path;
    use std::process::Command;
    use std::time::Duration;

    use serde_json::{Value, json};

    use super::{PLAN_ENV, StageError, judge_claude};
    use crate::platform::windows::stage2::{WindowsClaudePlan, check_generator_folder};
    use crate::platform::{self, Directory};
    use crate::protocol::{MAX_ARTIFACT, RelativePath};
    use crate::stages::join;

    const MAX_CLAUDE_RESULT: usize = 1024 * 1024;
    /// The runner stops this program, and with it Claude, at its own stage 2 timeout.
    const CLAUDE_LIMIT: Duration = Duration::from_secs(24 * 60 * 60);

    fn failed(message: impl Into<String>) -> StageError {
        StageError::new("generation_failed", message, true)
    }

    fn refused(message: impl Into<String>) -> StageError {
        StageError::new("generation_failed", message, false)
    }

    pub fn make_report(plan_file: &str, output_dir: &str) -> Result<Value, StageError> {
        let text = fs::read_to_string(plan_file)
            .map_err(|error| StageError::new("invalid_request", format!("reading the plan: {error}"), false))?;
        let plan: WindowsClaudePlan = serde_json::from_str(&text)
            .map_err(|error| StageError::new("invalid_request", format!("the plan is invalid: {error}"), false))?;
        let (program, arguments) = plan
            .argv
            .split_first()
            .ok_or_else(|| StageError::new("invalid_request", "the plan names no Claude program", false))?;
        for folder in [&plan.working_dir, &plan.temp_dir] {
            Directory::ensure(Path::new(folder)).map_err(|error| failed(format!("preparing {folder}: {error}")))?;
        }
        let mut command = Command::new(program);
        command
            .args(arguments)
            .current_dir(&plan.working_dir)
            .env("TEMP", &plan.temp_dir)
            .env("TMP", &plan.temp_dir)
            .env("TMPDIR", &plan.temp_dir)
            .env_remove(PLAN_ENV)
            .env_remove("MMR_STANDARD_GENERATE");
        let done = platform::run(command, b"", CLAUDE_LIMIT, &|| false, false)
            .map_err(|error| failed(format!("running Claude: {error}")))?
            .ok_or_else(|| failed("Claude was stopped"))?;
        let _ = std::io::stderr().write_all(&done.stderr);
        // A failure the broker recorded refuses the attempt whatever Claude printed or how it ended.
        if let Ok(reason) = fs::read_to_string(&plan.broker_failure) {
            return Err(refused(format!("the broker stopped the attempt: {}", reason.trim())));
        }
        if done.stdout.len() > MAX_CLAUDE_RESULT {
            return Err(failed("Claude result exceeds the size limit"));
        }
        let result: Value = serde_json::from_slice(&done.stdout)
            .map_err(|_| failed(format!("Claude printed no valid JSON result (exit {})", done.code)))?;
        if !result.is_object() {
            return Err(failed("Claude result must be a JSON object"));
        }
        // One line the runner reads for the cost and the turns, as it reads generate.py's on macOS and Linux.
        eprintln!("{result}");
        judge_claude(&result, done.code)?;
        let generator = Path::new(&plan.generator_dir);
        check_generator_folder(generator)
            .map_err(|error| refused(format!("the generator folder is not safe to read: {error}")))?;
        let name = Path::new(&plan.expected_report)
            .file_name()
            .map(|name| name.to_string_lossy().into_owned())
            .ok_or_else(|| failed("the plan names no report"))?;
        let relative = RelativePath::new(name.clone()).map_err(|error| failed(error.to_string()))?;
        let mut report = Directory::open(generator)
            .and_then(|directory| directory.trusted_input(&relative, MAX_ARTIFACT))
            .map_err(|error| failed(format!("Claude left no report to read: {error}")))?;
        let target = join(output_dir, &name);
        let mut out = fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&target)
            .map_err(|error| failed(format!("creating {target}: {error}")))?;
        let copied = std::io::copy(&mut (&mut report).take(MAX_ARTIFACT + 1), &mut out)
            .map_err(|error| failed(format!("copying the report: {error}")))?;
        if copied == 0 || copied > MAX_ARTIFACT {
            drop(out);
            let _ = fs::remove_file(&target);
            return Err(failed("the report is empty or exceeds the size limit"));
        }
        Ok(json!({"artifact": {"path": name, "media_type": plan.media_type}}))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_a_version_1_generate_request_with_an_absolute_output_is_accepted() {
        let output = if cfg!(windows) {
            r"C:\attempt\output"
        } else {
            "/attempt/output"
        };
        let good = json!({"version": 1, "stage": "generate", "output_dir": output}).to_string();
        assert_eq!(output_dir(good.as_bytes()).unwrap(), output);
        for bad in [
            json!({"version": 2, "stage": "generate", "output_dir": output}),
            json!({"version": 1, "stage": "files", "output_dir": output}),
            json!({"version": 1, "stage": "generate", "output_dir": "relative"}),
            json!({"version": 1, "stage": "generate"}),
        ] {
            let error = output_dir(bad.to_string().as_bytes()).unwrap_err();
            assert_eq!(error.code, "invalid_request", "{bad}");
        }
        assert_eq!(output_dir(b"not json").unwrap_err().code, "invalid_request");
    }

    #[test]
    fn claude_results_map_to_the_protocols_errors() {
        assert_eq!(judge_claude(&json!({"subtype": "success"}), 0), Ok(()));
        let budget = judge_claude(&json!({"subtype": "error_max_budget_usd"}), 1).unwrap_err();
        assert_eq!((budget.code, budget.retryable), ("budget_exceeded", false));
        for (result, exit) in [
            (json!({"subtype": "success"}), 1),
            (json!({"subtype": "error_during_execution"}), 0),
            (json!({"subtype": "success", "is_error": true}), 0),
            (json!({}), 0),
        ] {
            let error = judge_claude(&result, exit).unwrap_err();
            assert_eq!((error.code, error.retryable), ("generation_failed", true), "{result}");
        }
    }
}
