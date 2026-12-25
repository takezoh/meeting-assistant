//! The runner's log: `runner.log` in the log folder, in the Python runner's format, rotated at 2 MB with three
//! old files kept. With `verbose`, each message also goes to the terminal. Before `setup`, nothing is written.

use std::fs::{self, OpenOptions};
use std::io::Write;
use std::sync::Mutex;

use crate::platform::local_now;
use crate::stages::join;

const MAX_BYTES: u64 = 2_000_000;
const OLD_FILES: u32 = 3;

struct Sink {
    file: String,
    verbose: bool,
}

static SINK: Mutex<Option<Sink>> = Mutex::new(None);

pub fn setup(log_dir: &str, verbose: bool) -> std::io::Result<()> {
    fs::create_dir_all(log_dir)?;
    let sink = Sink {
        file: join(log_dir, "runner.log"),
        verbose,
    };
    *SINK.lock().unwrap_or_else(|poisoned| poisoned.into_inner()) = Some(sink);
    Ok(())
}

pub fn info(message: impl AsRef<str>) {
    write("INFO", message.as_ref());
}

pub fn warn(message: impl AsRef<str>) {
    write("WARNING", message.as_ref());
}

pub fn error(message: impl AsRef<str>) {
    write("ERROR", message.as_ref());
}

fn write(level: &str, message: &str) {
    let sink = SINK.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
    let Some(sink) = sink.as_ref() else { return };
    let (time, millis) = local_now();
    let line = format!("{},{millis:03} {level} {message}\n", time.format(' '));
    rotate_if_full(&sink.file, line.len() as u64);
    if let Ok(mut file) = OpenOptions::new().create(true).append(true).open(&sink.file) {
        let _ = file.write_all(line.as_bytes());
    }
    if sink.verbose {
        eprintln!("{message}");
    }
}

/// `runner.log` becomes `runner.log.1`, and so on up to `runner.log.3`, when the next line would pass 2 MB.
fn rotate_if_full(file: &str, adding: u64) {
    let size = fs::metadata(file).map_or(0, |metadata| metadata.len());
    if size == 0 || size + adding <= MAX_BYTES {
        return;
    }
    let _ = fs::remove_file(format!("{file}.{OLD_FILES}"));
    for n in (1..OLD_FILES).rev() {
        let _ = fs::rename(format!("{file}.{n}"), format!("{file}.{}", n + 1));
    }
    let _ = fs::rename(file, format!("{file}.1"));
}
