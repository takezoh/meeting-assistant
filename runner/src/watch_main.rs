#![cfg_attr(windows, windows_subsystem = "windows")]

//! The Windows watcher: starts the installed runner every minute without a window. On other systems it does nothing.

fn main() {
    #[cfg(windows)]
    meeting_minutes_runner::platform::windows::watch::main();
}
