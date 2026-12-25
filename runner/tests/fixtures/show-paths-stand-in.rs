//! A stand-in meeting-assistant used by the offline discovery tests.
//!
//! It answers `--show-paths` with the shape the recorder prints, or misbehaves in the modes the
//! runner must refuse. `MMR_STANDIN_CALLS` names a file that gets one line per invocation.

use std::env;
use std::fs::OpenOptions;
use std::io::Write;
use std::time::Duration;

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
    if let Some(path) = env::var_os("MMR_STANDIN_CALLS") {
        if let Ok(mut file) = OpenOptions::new().create(true).append(true).open(path) {
            let _ = writeln!(file, "{}", args.join(" "));
        }
    }
    if args != ["--show-paths"] {
        eprintln!("unexpected arguments: {:?}", args);
        std::process::exit(2);
    }
    let mode = env::var("MMR_STANDIN_MODE").unwrap_or_else(|_| "ok".into());
    let mut stdout = std::io::stdout();
    match mode.as_str() {
        "timeout" => std::thread::sleep(Duration::from_secs(30)),
        "nonzero" => {
            let code = env::var("MMR_STANDIN_CODE")
                .ok()
                .and_then(|value| value.parse().ok())
                .unwrap_or(1);
            eprintln!("recorder failed");
            std::process::exit(code);
        }
        "malformed" => {
            let _ = stdout.write_all(b"not json\n");
        }
        "multiline" => {
            let _ = stdout.write_all(
                concat!(
                    "{\"version\":1,\"recordings\":\"",
                    "/tmp/a",
                    "\"}\n",
                    "extra\n"
                )
                .as_bytes(),
            );
        }
        "oversized" => {
            let mut line = b"{\"version\":1,\"recordings\":\"".to_vec();
            line.extend(std::iter::repeat(b'a').take(300 * 1024));
            line.extend_from_slice(b"\"}\n");
            let _ = stdout.write_all(&line);
        }
        "ok" => {
            let path = env::var("MMR_STANDIN_PATH").unwrap_or_default();
            let version = env::var("MMR_STANDIN_VERSION")
                .ok()
                .and_then(|value| value.parse::<u32>().ok())
                .unwrap_or(1);
            let line = format!(
                "{{\"version\":{},\"recordings\":\"{}\"}}\n",
                version,
                escape(&path)
            );
            let _ = stdout.write_all(line.as_bytes());
        }
        other => {
            eprintln!("unknown stand-in mode {other}");
            std::process::exit(2);
        }
    }
    let _ = stdout.flush();
}
