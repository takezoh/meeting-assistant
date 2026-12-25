//! Operations that depend on the operating system. The backend is selected at compile time.

use std::path::PathBuf;

use crate::error::Result;

mod setup_common;

pub(crate) use setup_common::setup_command;
#[cfg(test)]
pub(crate) use setup_common::trusted_working_directory;

/// Extra user-selected read access for a custom processing script.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ReadGrant {
    File(PathBuf),
    Directory(PathBuf),
}

/// The result of trying to move an original recording to the OS trash.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum TrashResult {
    Trashed,
    Refused(String),
}

#[cfg(unix)]
pub mod unix;

#[cfg(unix)]
pub use unix::{
    Completed, Directory, KeepAwake, PYTHON_FLAGS, agent_loaded, check_processing, child_environment, claude_plan,
    create_private_file, custom, default_venv_python, install_agent, installed_meeting_assistant, installed_program,
    installed_skill, jobs_dir, keep_awake, local_epoch, local_now, log_dir, make_private_dir, mtime, notify,
    plain_path, remove_link, remove_program, remove_program_leftovers, run, set_executable, staging_dir, support_dir,
    take_lock, trash_recording, uninstall_agent, which,
};

#[cfg(unix)]
pub fn setup_port() -> Result<Box<dyn crate::setup::SetupPort>> {
    Ok(Box::new(unix::setup::UnixSetup::new()))
}

#[cfg(windows)]
pub mod windows;

#[cfg(all(windows, debug_assertions))]
pub use windows::check_processing_in;
#[cfg(windows)]
pub use windows::{
    Completed, Directory, KeepAwake, PYTHON_FLAGS, agent_loaded, check_processing, child_environment, claude_plan,
    create_private_file, custom, default_venv_python, install_agent, installed_meeting_assistant, installed_program,
    installed_skill, jobs_dir, keep_awake, local_epoch, local_now, log_dir, make_private_dir, mtime, notify,
    plain_path, remove_link, remove_program, remove_program_leftovers, run, set_executable, staging_dir, support_dir,
    take_lock, trash_recording, uninstall_agent, which,
};

#[cfg(windows)]
pub fn setup_port() -> Result<Box<dyn crate::setup::SetupPort>> {
    Ok(Box::new(windows::setup::WindowsSetup::new()))
}
