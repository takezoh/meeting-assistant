//! A stand-in Python and skill setup script for the Windows setup tests.
//!
//! It answers the version query, `setup.py --check` and the venv preparation with the lines the
//! runner parses, without starting Python or contacting Hugging Face.

use std::env;

fn main() {
    let args: Vec<String> = env::args().skip(1).collect();
    if args.iter().any(|arg| arg == "-c") {
        println!("3.13.18");
        return;
    }
    let venv = args
        .iter()
        .position(|arg| arg == "--venv-python")
        .and_then(|at| args.get(at + 1))
        .cloned()
        .unwrap_or_default();
    if args.iter().any(|arg| arg == "--check") {
        eprintln!("[setup] check: venv present: {venv}");
        eprintln!("[setup] check: pip ok");
        eprintln!("[setup] check: packages ok");
        eprintln!("[setup] check: token present");
        return;
    }
    eprintln!("[setup] access ok: CohereLabs/cohere-transcribe-03-2026");
    eprintln!("[setup] access ok: pyannote/speaker-diarization-community-1");
    println!("{venv}");
}
