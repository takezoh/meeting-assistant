//! The runner of Meeting Assistant: turns finished recordings into minutes without being asked. See README.md.
//!
//! Deciding code is pure, or acts only through [`runner::System`]: `time`, `decide`, `state`, `stages` and
//! `runner`. Acting code: `system` (the real system), `processing` (its stage methods), `platform` (operations
//! selected by the operating system), `files`, `log`, `config`, `skill` and `cli`.

pub mod cli;
pub mod config;
pub mod decide;
pub mod error;
pub mod files;
pub mod log;
pub mod minutes;
pub mod platform;
mod processing;
pub mod protocol;
pub mod runner;
pub mod setup;
pub mod sha256;
pub mod skill;
pub mod stages;
pub mod state;
pub mod system;
pub mod time;
