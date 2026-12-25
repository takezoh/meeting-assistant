//! Runs a Python fixture script as a Windows executable for verifier stand-ins.
//!
//! The verifier sets MMR_SCRIPT_LAUNCHER_PYTHON to its Python interpreter and
//! MMR_SCRIPT_LAUNCHER_TARGET to the fixture script, then starts this program with the
//! arguments the runner passed to the stand-in program.

use std::process::{Command, ExitCode};

fn main() -> ExitCode {
    let python = std::env::var_os("MMR_SCRIPT_LAUNCHER_PYTHON").expect("MMR_SCRIPT_LAUNCHER_PYTHON is set");
    let target = std::env::var_os("MMR_SCRIPT_LAUNCHER_TARGET").expect("MMR_SCRIPT_LAUNCHER_TARGET is set");
    let status = Command::new(python)
        .arg(target)
        .args(std::env::args_os().skip(1))
        .status()
        .expect("starting the fixture script");
    ExitCode::from(status.code().unwrap_or(1) as u8)
}
