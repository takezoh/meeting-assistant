//! A stand-in ffmpeg or ffprobe for the Windows setup tests.
//!
//! It reports a version line naming itself, so a copied runtime can be validated in the container
//! without a real media program.

use std::env;
use std::path::Path;

fn main() {
    let name = env::current_exe()
        .ok()
        .as_deref()
        .and_then(Path::file_stem)
        .map(|name| name.to_string_lossy().to_ascii_lowercase())
        .unwrap_or_else(|| "ffmpeg".into());
    if env::args().skip(1).any(|arg| arg == "-version") {
        println!("{name} version test");
    }
}
