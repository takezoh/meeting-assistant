//! The Windows setup port: the recorder payload and its receipt, the runner's transcription-only
//! install, the skill's environment, and the watcher's logon entry and loop.

use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::Duration;

use crate::config::{self, Config};
use crate::error::{Context, Error, Result};
use crate::files;
use crate::platform;
use crate::setup::{
    ArmResult, ClaudeCheck, ContainerCheck, ContainerPreparation, Inspection, Platform, RecorderCheck, RecordingsCheck,
    RunnerInstall, SetupPort, ToolCheck, VenvPreparation, sha256_hex,
};
use crate::skill;
use crate::stages::join;

use super::install::{Layout, SettingsAction, SystemPort, WatchPort, install};
use super::lock_held;

const INSTALLER_TIMEOUT: Duration = Duration::from_secs(300);
const RECEIPT: &str = "assistant-install.receipt";

#[derive(Default)]
pub struct WindowsSetup;

impl WindowsSetup {
    pub fn new() -> WindowsSetup {
        WindowsSetup
    }
}

struct Assistant {
    path: String,
    digest: String,
}

fn validate_assistant(path: &str) -> Result<Assistant> {
    if path.is_empty() || path.chars().any(char::is_control) {
        return Err(Error::new(format!("invalid meeting-assistant path {path:?}")));
    }
    let path = config::absolute_path(Path::new(path))?;
    let metadata =
        fs::metadata(&path).map_err(|error| Error::new(format!("meeting-assistant {}: {error}", path.display())))?;
    if !metadata.is_file() {
        return Err(Error::new(format!(
            "meeting-assistant {} is not a regular file",
            path.display()
        )));
    }
    let bytes = fs::read(&path).context(|| format!("reading meeting-assistant {}", path.display()))?;
    let digest = sha256_hex(&bytes);
    Ok(Assistant {
        path: path.to_string_lossy().into_owned(),
        digest,
    })
}

fn receipt_path() -> String {
    join(&platform::support_dir(), RECEIPT)
}

fn installed_assistant_matches(digest: &str) -> bool {
    let Some(installed) = platform::installed_meeting_assistant() else {
        return false;
    };
    fs::read(&installed)
        .map(|bytes| sha256_hex(&bytes) == digest)
        .unwrap_or(false)
}

fn config_or_none() -> Result<Option<Config>> {
    let path = config::config_path();
    match fs::symlink_metadata(&path) {
        Ok(_) => Ok(Some(Config::load(&path)?)),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(error) => Err(error).context(|| format!("reading {path}"))?,
    }
}

fn files_equal(a: &Path, b: &Path) -> bool {
    let Ok(left) = fs::read(a) else { return false };
    let Ok(right) = fs::read(b) else { return false };
    left == right
}

fn source_watch_program() -> Option<PathBuf> {
    let current = std::env::current_exe().ok()?;
    Some(current.parent()?.join("meeting-minutes-runner-watch.exe"))
}

fn source_minutes_program() -> Option<PathBuf> {
    let current = std::env::current_exe().ok()?;
    Some(current.parent()?.join(platform::windows::MINUTES_PROGRAM))
}

fn runner_installed(config: &Option<Config>) -> bool {
    if config.is_none() {
        return false;
    }
    let program = PathBuf::from(platform::installed_program());
    let watch = PathBuf::from(platform::windows::installed_watch_program());
    let Ok(current) = std::env::current_exe() else {
        return false;
    };
    let Some(source_watch) = source_watch_program() else {
        return false;
    };
    let Some(source_minutes) = source_minutes_program() else {
        return false;
    };
    let minutes = PathBuf::from(platform::windows::installed_minutes_program());
    skill::check(&platform::installed_skill()).is_ok()
        && files_equal(&current, &program)
        && files_equal(&source_watch, &watch)
        && files_equal(&source_minutes, &minutes)
}

fn assistant_install_command(path: &str) -> Command {
    let mut command = crate::platform::setup_command(path);
    command.arg("--install");
    command
}

impl SetupPort for WindowsSetup {
    fn inspect(&mut self, assistant: Option<&str>) -> Result<Inspection> {
        let mut inspection = Inspection::for_platform(Platform::Windows);
        let config = config_or_none()?;
        let lock_path = config
            .as_ref()
            .map(|config| config.lock_file.clone())
            .unwrap_or_else(|| join(&platform::support_dir(), "runner.lock"));
        inspection.busy = lock_held(&lock_path)?;
        let installed_path = platform::installed_meeting_assistant().unwrap_or_default();
        inspection.recorder = match assistant {
            Some(path) => match validate_assistant(path) {
                Ok(assistant) => {
                    if installed_assistant_matches(&assistant.digest) {
                        RecorderCheck::Ready {
                            detail: format!("installed at {installed_path}"),
                        }
                    } else if Path::new(&installed_path).is_file() {
                        RecorderCheck::NeedsInstall {
                            detail: format!("the installed meeting-assistant differs from {}", assistant.path),
                        }
                    } else {
                        RecorderCheck::NeedsInstall {
                            detail: format!("meeting-assistant is not installed (payload {})", assistant.path),
                        }
                    }
                }
                Err(error) => RecorderCheck::InvalidAssistant(error.to_string()),
            },
            None => {
                if Path::new(&installed_path).is_file() {
                    RecorderCheck::Ready {
                        detail: format!("installed at {installed_path}"),
                    }
                } else {
                    RecorderCheck::NotInstalled
                }
            }
        };
        let minutes = config.as_ref().is_some_and(|config| config.generate);
        let (replacements, replacement_error) = match super::lanes::processing_has_replacement(&config::config_path()) {
            Ok(replacements) => (replacements, None),
            Err(error) => (false, Some(error.to_string())),
        };
        inspection.minutes = minutes;
        inspection.runner_installed = runner_installed(&config);
        if inspection.runner_installed {
            inspection.runner_detail = if minutes || replacements {
                format!(
                    "installed at {} with the skill in {}",
                    platform::installed_program(),
                    platform::installed_skill()
                )
            } else {
                format!(
                    "installed for transcription only at {} with the skill in {}",
                    platform::installed_program(),
                    platform::installed_skill()
                )
            };
        }
        let installed_watch = platform::windows::installed_watch_program();
        inspection.watcher_registered = platform::windows::registry::is_registered(&installed_watch)?;
        inspection.watcher_running = platform::windows::watch::loop_running(&platform::windows::watch_lock_path())?;
        inspection.ffmpeg = match platform::which("ffmpeg") {
            Some(path) => ToolCheck::Ready { detail: path },
            None => ToolCheck::Missing,
        };
        inspection.ffprobe = match platform::which("ffprobe") {
            Some(path) => ToolCheck::Ready { detail: path },
            None => ToolCheck::Missing,
        };
        inspection.python = super::super::setup_common::find_python(&["python", "python3"]);
        let default_venv = platform::default_venv_python();
        let venv_path = config
            .as_ref()
            .map(|config| config.venv_python.clone())
            .unwrap_or_else(|| default_venv.clone());
        inspection.custom_venv = config.as_ref().is_some_and(|config| config.venv_python != default_venv);
        let (venv, access) = super::super::setup_common::run_setup_check(
            &inspection.python,
            &venv_path,
            inspection.custom_venv,
            &platform::installed_skill(),
        );
        inspection.venv = venv;
        inspection.access = access;
        if minutes {
            let configured = config.as_ref().map(|config| config.claude.clone()).unwrap_or_default();
            let claude = if !configured.is_empty() {
                Some(configured)
            } else {
                platform::which("claude")
            };
            inspection.claude = match claude {
                Some(path) if Path::new(&path).is_file() => ClaudeCheck::Ready {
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
        let support_dir = platform::support_dir();
        let artifacts_present = matches!(
            super::confinement::profile_present(&super::replacements::active_profile_name()),
            Ok(true)
        ) || Path::new(&super::runtime::confined_root(&support_dir)).exists()
            || Path::new(&super::gate::record_path(&support_dir)).exists();
        inspection.container_leftovers = replacement_error.is_none() && !minutes && !replacements && artifacts_present;
        inspection.container = if let Some(error) = replacement_error {
            ContainerCheck::Missing {
                detail: format!("not ready: processing.toml replacement scripts could not be checked ({error})"),
                next: "install the runner and its skill venv, or fix processing.toml, then run setup again".into(),
            }
        } else if minutes || replacements {
            let profile_name = super::replacements::active_profile_name();
            let support = platform::support_dir();
            let skill_dir = platform::installed_skill();
            let mut missing = Vec::new();
            match super::confinement::profile_present(&profile_name) {
                Ok(true) => {}
                Ok(false) => missing.push(format!("profile {profile_name}")),
                Err(error) => missing.push(format!("profile {profile_name} could not be read ({error})")),
            }
            if super::runtime::current_layout(&support).is_err() {
                missing.push("confined runtime copies".into());
            }
            if super::gate::require_passed(&support).is_err() {
                missing.push("offline self-check pass record".into());
            }
            if skill::check(&skill_dir).is_err() {
                missing.push("installed skill".into());
            }
            if missing.is_empty() {
                ContainerCheck::Ready {
                    detail: format!(
                        "AppContainer profile {profile_name}, confined runtime copies and offline self-check pass record are ready"
                    ),
                }
            } else {
                ContainerCheck::Missing {
                    detail: format!("not ready: missing {}", missing.join(", ")),
                    next: "run setup without --check to create the confined runtime and run the offline self-check"
                        .into(),
                }
            }
        } else {
            ContainerCheck::NotNeeded
        };
        inspection.install_command = None;
        Ok(inspection)
    }

    fn install_assistant(&mut self, assistant: &str) -> Result<String> {
        let assistant = validate_assistant(assistant)?;
        let command = assistant_install_command(&assistant.path);
        let done = platform::run(command, b"", INSTALLER_TIMEOUT, &|| false, false)?
            .ok_or_else(|| Error::new("meeting-assistant --install did not finish"))?;
        if done.code != 0 {
            return Err(Error::new(format!(
                "meeting-assistant --install exited with {}: {}",
                done.code,
                super::super::setup_common::last_lines(&done.stderr, 5)
            )));
        }
        let installed = platform::installed_meeting_assistant().unwrap_or_default();
        if !installed_assistant_matches(&assistant.digest) {
            return Err(Error::new(format!(
                "meeting-assistant --install exited 0 but the installed executable at {installed} is missing or differs from {}",
                assistant.path
            )));
        }
        files::write_atomically(&receipt_path(), &format!("{}\n", assistant.digest))?;
        Ok(format!("installed at {installed} from {}", assistant.path))
    }

    fn install_runner(&mut self) -> Result<RunnerInstall> {
        let path = config::config_path();
        let (config, action) = if Path::new(&path).exists() {
            (Config::load(&path)?, SettingsAction::Keep)
        } else {
            let now = platform::local_now().0.to_string();
            let mut config = Config::new(None, String::new(), now, String::new(), platform::default_venv_python());
            config.generate = false;
            (config, SettingsAction::New)
        };
        let current = std::env::current_exe().context(|| "finding this program".into())?;
        let source_program = current.to_string_lossy().into_owned();
        let source_watch = source_watch_program()
            .map(|path| path.to_string_lossy().into_owned())
            .unwrap_or_default();
        let source_minutes = source_minutes_program()
            .map(|path| path.to_string_lossy().into_owned())
            .unwrap_or_default();
        let layout = Layout {
            config_path: path,
            skill_dir: platform::installed_skill(),
            installed_program: platform::installed_program(),
            installed_watch: platform::windows::installed_watch_program(),
            installed_minutes: platform::windows::installed_minutes_program(),
            runner_lock: config.lock_file.clone(),
            support_dir: platform::support_dir(),
            source_program,
            source_watch,
            source_minutes,
        };
        let mut port = SystemPort {
            watch_lock: platform::windows::watch_lock_path(),
            stop_event: platform::windows::watch_event_name(),
            support_dir: layout.support_dir.clone(),
        };
        let done = install(&config, action, &layout, false, &mut port)?;
        match done.code {
            0 => Ok(RunnerInstall::Done {
                detail: if config.generate {
                    format!(
                        "installed at {} with the skill in {}",
                        layout.installed_program, layout.skill_dir
                    )
                } else {
                    format!(
                        "installed for transcription only at {} with the skill in {}",
                        layout.installed_program, layout.skill_dir
                    )
                },
            }),
            1 => Ok(RunnerInstall::Busy),
            _ => Err(Error::new(done.lines.join(" "))),
        }
    }

    fn prepare_venv(&mut self) -> Result<VenvPreparation> {
        let config = config_or_none()?;
        let default_venv = platform::default_venv_python();
        let venv_path = config
            .as_ref()
            .map(|config| config.venv_python.clone())
            .unwrap_or_else(|| default_venv.clone());
        let custom = config.as_ref().is_some_and(|config| config.venv_python != default_venv);
        let python = super::super::setup_common::find_python(&["python", "python3"]);
        super::super::setup_common::prepare_venv(&python, &venv_path, custom, &platform::installed_skill())
    }

    fn check_recordings(&mut self) -> Result<RecordingsCheck> {
        let config = config_or_none()?.unwrap_or_else(|| {
            Config::new(
                None,
                String::new(),
                String::new(),
                String::new(),
                platform::default_venv_python(),
            )
        });
        Ok(match config::resolve_recordings(&config) {
            Ok(folder) => RecordingsCheck::Ready {
                detail: format!("folder {folder}"),
            },
            Err(error) => RecordingsCheck::Missing {
                detail: error.to_string(),
            },
        })
    }

    fn prepare_container(&mut self) -> Result<ContainerPreparation> {
        let config_path = config::config_path();
        let config = config_or_none()?;
        let minutes = config.as_ref().is_some_and(|config| config.generate);
        let replacements = match super::lanes::processing_has_replacement(&config_path) {
            Ok(replacements) => replacements,
            Err(error) => {
                if minutes
                    && let Some(mut updated) = config_or_none()?
                    && updated.generate
                {
                    updated.generate = false;
                    updated.save(&config_path)?;
                }
                let suffix = if minutes {
                    "; minutes were left off and recordings are transcribed only"
                } else {
                    "; replacement scripts were left off"
                };
                return Err(Error::new(format!(
                    "reading processing.toml for replacement scripts failed: {error}{suffix}"
                )));
            }
        };
        let support = platform::support_dir();
        let skill_dir = platform::installed_skill();
        if !minutes && !replacements {
            super::lanes::remove_all_if_present(&support, &skill_dir)?;
            return Ok(ContainerPreparation::NotNeeded);
        }
        let result = (|| -> Result<String> {
            let venv_python = config
                .as_ref()
                .map(|config| config.venv_python.clone())
                .unwrap_or_default();
            let ffmpeg = platform::which("ffmpeg").ok_or_else(|| Error::new("ffmpeg was not found on PATH"))?;
            let ffprobe = platform::which("ffprobe").ok_or_else(|| Error::new("ffprobe was not found on PATH"))?;
            let sources = super::runtime::RuntimeSources {
                skill_venv_python: venv_python,
                ffmpeg,
                ffprobe,
            };
            super::lanes::ensure(&support, &skill_dir, &sources)
        })();
        match result {
            Ok(detail) => Ok(ContainerPreparation::Ready { detail }),
            Err(error) => {
                if minutes
                    && let Some(mut updated) = config_or_none()?
                    && updated.generate
                {
                    updated.generate = false;
                    updated.save(&config_path)?;
                }
                let suffix = if minutes {
                    "; minutes were left off and recordings are transcribed only"
                } else {
                    "; replacement scripts were left off"
                };
                Err(Error::new(format!("{error}{suffix}")))
            }
        }
    }

    fn arm_watcher(&mut self) -> Result<ArmResult> {
        if super::test_watcher_unarmed() {
            return Ok(ArmResult::Armed {
                detail: "running; starts by itself at logon".into(),
            });
        }
        let config = config_or_none()?;
        let lock_path = config
            .as_ref()
            .map(|config| config.lock_file.clone())
            .unwrap_or_else(|| join(&platform::support_dir(), "runner.lock"));
        let _lock = match platform::take_lock(&lock_path)? {
            Some(lock) => lock,
            None => return Ok(ArmResult::Busy),
        };
        let mut port = SystemPort {
            watch_lock: platform::windows::watch_lock_path(),
            stop_event: platform::windows::watch_event_name(),
            support_dir: platform::support_dir(),
        };
        let watch = platform::windows::installed_watch_program();
        let registered = port.is_registered(&watch)?;
        let running = port.is_loop_running()?;
        if !registered {
            port.register(&watch)?;
        }
        if !running {
            port.start_loop(&watch)?;
        }
        Ok(ArmResult::Armed {
            detail: "running; starts by itself at logon".into(),
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::ffi::OsStr;

    #[test]
    fn the_assistant_installer_command_uses_the_trusted_working_directory_and_environment() {
        let command = assistant_install_command(r"C:\pkg\meeting-assistant.exe");
        let expected = crate::platform::trusted_working_directory();
        assert_eq!(command.get_current_dir(), Some(Path::new(&expected)));
        assert!(command.get_args().any(|arg| arg == "--install"));
        assert!(
            command
                .get_envs()
                .any(|(key, value)| key == OsStr::new("NoDefaultCurrentDirectoryInExePath")
                    && value == Some(OsStr::new("1")))
        );
        if let Ok(current) = std::env::current_dir() {
            assert_ne!(command.get_current_dir(), Some(current.as_path()));
        }
    }
}
