//! A stand-in meeting-assistant installer for the setup tests.
//!
//! Its `--install` copies itself to `%LOCALAPPDATA%\Programs\MeetingAssistant\meeting-assistant.exe`
//! and writes one line to the marker named by `MMR_SETUP_ASSISTANT_MARKER`. Its `--show-paths`
//! prints the folder named by `MMR_SETUP_RECORDINGS` and does nothing else.

use std::env;
use std::fs::{self, OpenOptions};
use std::io::Write;
use std::path::Path;

fn escape(text: &str) -> String {
    let mut out = String::new();
    for character in text.chars() {
        match character {
            '"' => out.push_str("\\\""),
            '\\' => out.push_str("\\\\"),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            c if c.is_control() => out.push_str(&format!("\\u{:04x}", c as u32)),
            c => out.push(c),
        }
    }
    out
}

fn main() {
    let args: Vec<String> = env::args().skip(1).collect();
    match args.as_slice() {
        [flag] if flag == "--install" => {
            let local = env::var("LOCALAPPDATA").expect("LOCALAPPDATA is needed");
            let folder = Path::new(&local).join("Programs").join("MeetingAssistant");
            fs::create_dir_all(&folder).expect("creating the installed recorder folder");
            let executable = env::current_exe().expect("finding this stand-in");
            fs::copy(&executable, folder.join("meeting-assistant.exe")).expect("installing the stand-in");
            let marker = env::var("MMR_SETUP_ASSISTANT_MARKER").expect("MMR_SETUP_ASSISTANT_MARKER is needed");
            let mut file = OpenOptions::new()
                .create(true)
                .append(true)
                .open(marker)
                .expect("opening the setup marker");
            writeln!(file, "install").expect("writing the setup marker");
        }
        [flag] if flag == "--show-paths" => {
            let recordings = env::var("MMR_SETUP_RECORDINGS").expect("MMR_SETUP_RECORDINGS is needed");
            println!("{{\"version\":1,\"recordings\":\"{}\"}}", escape(&recordings));
        }
        other => {
            eprintln!("unexpected arguments for the setup stand-in: {other:?}");
            std::process::exit(2);
        }
    }
}
