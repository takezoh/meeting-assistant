//! The Unix (macOS in practice) setup port: checks the signed app, the tools, the skill's environment,
//! the gated models and Claude for minutes, and ends with the install command for the configured mode.

use std::fs;
use std::os::unix::fs::PermissionsExt;

use crate::config::{self, Config};
use crate::error::{Context, Error, Result};
use crate::platform;
use crate::setup::{
    ArmResult, ClaudeCheck, Inspection, Platform, RecorderCheck, RecordingsCheck, RunnerInstall, SetupPort, ToolCheck,
    VenvPreparation,
};
use crate::stages::join;

use super::lock_held;

#[derive(Default)]
pub struct UnixSetup;

impl UnixSetup {
    pub fn new() -> UnixSetup {
        UnixSetup
    }
}

fn default_venv_python() -> String {
    expand_user(&platform::default_venv_python())
}

fn expand_user(path: &str) -> String {
    match path.strip_prefix('~') {
        Some("") => config::home(),
        Some(rest) if rest.starts_with('/') => format!("{}{rest}", config::home()),
        _ => path.to_string(),
    }
}

fn config_or_none() -> Result<Option<Config>> {
    let path = config::config_path();
    match fs::symlink_metadata(&path) {
        Ok(_) => Ok(Some(Config::load(&path)?)),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(error) => Err(error).context(|| format!("reading {path}"))?,
    }
}

fn is_executable(path: &str) -> bool {
    fs::metadata(path).is_ok_and(|metadata| metadata.is_file() && metadata.permissions().mode() & 0o111 != 0)
}

fn install_command(config: &Option<Config>, minutes: bool) -> String {
    if minutes {
        let name = config
            .as_ref()
            .map(|config| config.self_name.clone())
            .filter(|name| !name.is_empty())
            .unwrap_or_else(|| "<your name as on your own tile>".into());
        format!(
            "meeting-minutes-runner install --self-name \"{}\"",
            name.replace('"', "\\\"")
        )
    } else {
        "meeting-minutes-runner install --transcription-only".into()
    }
}

impl SetupPort for UnixSetup {
    fn inspect(&mut self, _assistant: Option<&str>) -> Result<Inspection> {
        let mut inspection = Inspection::for_platform(Platform::Mac);
        let config = config_or_none()?;
        let lock_path = config
            .as_ref()
            .map(|config| config.lock_file.clone())
            .unwrap_or_else(|| join(&platform::support_dir(), "runner.lock"));
        inspection.busy = lock_held(&lock_path)?;
        inspection.minutes = config.as_ref().map(|config| config.generate).unwrap_or(true);
        inspection.install_command = Some(install_command(&config, inspection.minutes));
        inspection.recorder = match platform::installed_meeting_assistant() {
            Some(path) if is_executable(&path) => RecorderCheck::Ready {
                detail: format!("installed at {path}"),
            },
            Some(path) => {
                RecorderCheck::InvalidAssistant(format!("the Meeting Assistant executable at {path} is not executable"))
            }
            None => RecorderCheck::AppNotInstalled,
        };
        inspection.runner_installed = false;
        inspection.watcher_registered = false;
        inspection.watcher_running = false;
        inspection.ffmpeg = match platform::which("ffmpeg") {
            Some(path) => ToolCheck::Ready { detail: path },
            None => ToolCheck::Missing,
        };
        inspection.ffprobe = match platform::which("ffprobe") {
            Some(path) => ToolCheck::Ready { detail: path },
            None => ToolCheck::Missing,
        };
        inspection.python =
            super::super::setup_common::find_python(&["python3", "python3.14", "python3.13", "python3.12"]);
        let default_venv = default_venv_python();
        let venv_path = config
            .as_ref()
            .map(|config| expand_user(&config.venv_python))
            .unwrap_or_else(|| default_venv.clone());
        inspection.custom_venv = config
            .as_ref()
            .is_some_and(|config| expand_user(&config.venv_python) != default_venv);
        let (venv, access) = super::super::setup_common::run_setup_check(
            &inspection.python,
            &venv_path,
            inspection.custom_venv,
            &platform::installed_skill(),
        );
        inspection.venv = venv;
        inspection.access = access;
        if inspection.minutes {
            let configured = config
                .as_ref()
                .map(|config| expand_user(&config.claude))
                .unwrap_or_default();
            let claude = if !configured.is_empty() {
                Some(configured)
            } else {
                platform::which("claude")
            };
            inspection.claude = match claude {
                Some(path) if is_executable(&path) => ClaudeCheck::Ready {
                    detail: format!(
                        "found at {path}; login status is not checked here. Run `claude` once to log in. Minutes send the transcript and screen frames to Anthropic, and each run is capped by max_budget_usd."
                    ),
                },
                Some(path) => ClaudeCheck::Missing {
                    detail: format!("the claude executable at {path} is not executable"),
                    next: "install Claude Code, run `claude` once to log in, or install for transcription only with `meeting-minutes-runner install --transcription-only`".into(),
                },
                None => ClaudeCheck::Missing {
                    detail: "claude was not found on PATH".into(),
                    next: "install Claude Code, run `claude` once to log in, or install for transcription only with `meeting-minutes-runner install --transcription-only`".into(),
                },
            };
        } else {
            inspection.claude = ClaudeCheck::NotNeeded;
        }
        Ok(inspection)
    }

    fn install_assistant(&mut self, _assistant: &str) -> Result<String> {
        Err(Error::new(
            "setup does not install meeting-assistant on a Mac; install it from its signed disk image",
        ))
    }

    fn install_runner(&mut self) -> Result<RunnerInstall> {
        Err(Error::new(
            "setup does not install the runner on a Mac; run the install command it prints",
        ))
    }

    fn prepare_venv(&mut self) -> Result<VenvPreparation> {
        let config = config_or_none()?;
        let default_venv = default_venv_python();
        let venv_path = config
            .as_ref()
            .map(|config| expand_user(&config.venv_python))
            .unwrap_or_else(|| default_venv.clone());
        let custom = config
            .as_ref()
            .is_some_and(|config| expand_user(&config.venv_python) != default_venv);
        let python = super::super::setup_common::find_python(&["python3", "python3.14", "python3.13", "python3.12"]);
        super::super::setup_common::prepare_venv(&python, &venv_path, custom, &platform::installed_skill())
    }

    fn check_recordings(&mut self) -> Result<RecordingsCheck> {
        let config = config_or_none()?
            .unwrap_or_else(|| Config::new(None, String::new(), String::new(), String::new(), default_venv_python()));
        Ok(match config::resolve_recordings(&config) {
            Ok(folder) => RecordingsCheck::Ready {
                detail: format!("folder {folder}"),
            },
            Err(error) => RecordingsCheck::Missing {
                detail: error.to_string(),
            },
        })
    }

    fn arm_watcher(&mut self) -> Result<ArmResult> {
        Err(Error::new("the watcher is armed by install on a Mac"))
    }
}
