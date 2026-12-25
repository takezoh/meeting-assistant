//! `meeting-minutes`: the bundled minutes program on Windows. The runner starts it for the generate stage, and
//! Claude starts its `broker` command for its one tool. See `meeting_minutes_runner::minutes`.

use std::process::ExitCode;

fn main() -> ExitCode {
    let args: Vec<_> = std::env::args_os().skip(1).collect();
    meeting_minutes_runner::minutes::main(&args)
}
