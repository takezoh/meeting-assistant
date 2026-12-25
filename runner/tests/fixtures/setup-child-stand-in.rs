//! A stand-in child program for the setup security tests.
//!
//! When a `safe-tool` marker sits beside it, it behaves as a harmless ffmpeg, ffprobe or
//! curl that reports a version or writes a small get-pip fixture. Otherwise it only appends
//! its file name to `MMR_SETUP_CHILD_MARKER` and exits 1, so a test can tell that a program
//! planted in the current directory ran.

use std::env;
use std::fs::{self, OpenOptions};
use std::io::Write;
use std::path::Path;

fn main() {
    let executable = env::current_exe().expect("finding this stand-in");
    let folder = executable.parent().expect("the stand-in has a parent");
    if folder.join("safe-tool").exists() {
        let args: Vec<String> = env::args().skip(1).collect();
        if args.iter().any(|arg| arg == "-version") {
            let name = executable.file_name().unwrap().to_string_lossy().to_ascii_lowercase();
            if name.contains("ffprobe") {
                println!("ffprobe version test");
            } else {
                println!("ffmpeg version test");
            }
        }
        if let Some(at) = args.iter().position(|arg| arg == "-o") {
            if let Some(path) = args.get(at + 1) {
                let script = r#"import pathlib
import sysconfig

purelib = pathlib.Path(sysconfig.get_path("purelib"))
pip = purelib / "pip"
pip.mkdir(parents=True, exist_ok=True)
(pip / "__init__.py").write_text("", encoding="utf-8")
(pip / "__main__.py").write_text(
    "import sys\nprint('pip 24.0')\nsys.exit(0)\n", encoding="utf-8")
"#;
                fs::write(path, script).expect("writing the get-pip fixture");
            }
        }
        return;
    }
    let marker = env::var("MMR_SETUP_CHILD_MARKER").expect("MMR_SETUP_CHILD_MARKER is needed");
    let mut file = OpenOptions::new()
        .create(true)
        .append(true)
        .open(Path::new(&marker))
        .expect("opening the setup child marker");
    let name = executable.file_name().unwrap().to_string_lossy();
    writeln!(file, "{name}").expect("writing the setup child marker");
    std::process::exit(1);
}
