//! Probes and the skill bootstrap shared by the Windows and Unix setup ports.

use std::path::Path;
use std::process::Command;
use std::time::Duration;

use crate::error::{Error, Result};
use crate::platform;
use crate::setup::{AccessCheck, PythonCheck, VenvCheck, VenvPreparation, parse_model_access, parse_setup_check};
use crate::skill;
use crate::stages::join;

const CHECK_TIMEOUT: Duration = Duration::from_secs(120);
const SETUP_TIMEOUT: Duration = Duration::from_secs(30 * 60);

pub(crate) fn trusted_working_directory() -> String {
    let skill = platform::installed_skill();
    if Path::new(&skill).is_dir() {
        return skill;
    }
    let support = platform::support_dir();
    if Path::new(&support).is_dir() {
        return support;
    }
    #[cfg(windows)]
    {
        let root = std::env::var("SystemRoot").unwrap_or_else(|_| r"C:\Windows".into());
        Path::new(&root).join("System32").to_string_lossy().into_owned()
    }
    #[cfg(not(windows))]
    {
        "/".into()
    }
}

pub(crate) fn setup_command(program: &str) -> Command {
    let mut command = Command::new(program);
    command.current_dir(trusted_working_directory());
    #[cfg(windows)]
    command.env("NoDefaultCurrentDirectoryInExePath", "1");
    command
}

pub(crate) fn python_version_command(program: &str) -> Command {
    let mut command = setup_command(program);
    command
        .args(["-P", "-c", "import sys; print('%d.%d.%d' % sys.version_info[:3])"])
        .env("PYTHONDONTWRITEBYTECODE", "1");
    command
}

pub(crate) fn setup_check_command(program: &str, script: &str, venv_path: &str) -> Command {
    let mut command = setup_command(program);
    command
        .args(["-P", script, "--check", "--venv-python", venv_path])
        .env("PYTHONUTF8", "1")
        .env("PYTHONDONTWRITEBYTECODE", "1")
        .env("PYANNOTE_METRICS_ENABLED", "0");
    command
}

pub(crate) fn prepare_venv_command(program: &str, script: &str, custom_venv: Option<&str>) -> Command {
    let mut command = setup_command(program);
    command.arg("-P").arg(script);
    if let Some(path) = custom_venv {
        command.arg("--venv-python").arg(path);
    }
    command.env("PYTHONUTF8", "1").env("PYANNOTE_METRICS_ENABLED", "0");
    command
}

pub(crate) fn find_python(candidates: &[&str]) -> PythonCheck {
    let mut too_old: Option<String> = None;
    for name in candidates {
        let Some(program) = platform::which(name) else {
            continue;
        };
        let command = python_version_command(&program);
        match platform::run(command, b"", Duration::from_secs(10), &|| false, false) {
            Ok(Some(done)) if done.code == 0 => {
                let version = String::from_utf8_lossy(&done.stdout).trim().to_string();
                let parts: Vec<u32> = version.split('.').filter_map(|part| part.parse().ok()).collect();
                if parts.len() >= 2 && (parts[0] > 3 || (parts[0] == 3 && parts[1] >= 12)) {
                    return PythonCheck::Ready {
                        program,
                        version: format!("Python {version}"),
                    };
                }
                too_old = Some(format!(
                    "Python {version} was found at {program}; 3.12 or later is needed"
                ));
            }
            Ok(Some(done)) => {
                too_old = Some(format!(
                    "{program} could not report its Python version (exit {})",
                    done.code
                ));
            }
            Ok(None) => {}
            Err(error) => {
                too_old = Some(format!("{program} could not report its Python version: {error}"));
            }
        }
    }
    PythonCheck::Missing {
        detail: too_old.unwrap_or_else(|| "Python 3.12 or later was not found on PATH".into()),
    }
}

pub(crate) fn last_lines(bytes: &[u8], count: usize) -> String {
    let text = String::from_utf8_lossy(bytes);
    let lines: Vec<&str> = text.lines().map(str::trim).filter(|line| !line.is_empty()).collect();
    let start = lines.len().saturating_sub(count);
    let joined = lines[start..].join(" | ");
    joined.chars().take(1200).collect()
}

pub(crate) fn run_setup_check(
    python: &PythonCheck,
    venv_path: &str,
    custom_venv: bool,
    skill_dir: &str,
) -> (VenvCheck, AccessCheck) {
    let program = match python {
        PythonCheck::Ready { program, .. } => program,
        PythonCheck::Missing { detail } => {
            return (
                VenvCheck::Missing {
                    detail: format!("not checked until Python 3.12 or later is ready ({detail})"),
                    next: "finish the Python item above, then run setup again".into(),
                },
                AccessCheck::Unverified {
                    detail: "model access is not checked yet".into(),
                },
            );
        }
    };
    if skill::check(skill_dir).is_err() {
        return (
            VenvCheck::Missing {
                detail: format!("the runner's skill is not installed at {skill_dir}"),
                next: "run setup without --check to install the skill and prepare the environment".into(),
            },
            AccessCheck::Unverified {
                detail: "model access is not checked yet".into(),
            },
        );
    }
    let script = join(&join(skill_dir, "scripts"), "setup.py");
    let command = setup_check_command(program, &script, venv_path);
    let done = match platform::run(command, b"", CHECK_TIMEOUT, &|| false, false) {
        Ok(Some(done)) => done,
        Ok(None) => {
            return (
                VenvCheck::Failed {
                    detail: "checking the skill's environment did not finish".into(),
                },
                AccessCheck::Failed {
                    detail: "model access could not be checked".into(),
                },
            );
        }
        Err(error) => {
            return (
                VenvCheck::Failed {
                    detail: format!("checking the skill's environment failed: {error}"),
                },
                AccessCheck::Failed {
                    detail: "model access could not be checked".into(),
                },
            );
        }
    };
    let combined = format!(
        "{}{}",
        String::from_utf8_lossy(&done.stdout),
        String::from_utf8_lossy(&done.stderr)
    );
    if !combined.contains("[setup] check:") {
        let detail = last_lines(combined.as_bytes(), 4);
        return (
            VenvCheck::Failed {
                detail: format!("setup.py --check failed (exit {}): {detail}", done.code),
            },
            AccessCheck::Failed {
                detail: "model access could not be checked".into(),
            },
        );
    }
    parse_setup_check(&combined, venv_path, custom_venv)
}

pub(crate) fn prepare_venv(
    python: &PythonCheck,
    venv_path: &str,
    custom_venv: bool,
    skill_dir: &str,
) -> Result<VenvPreparation> {
    let program = match python {
        PythonCheck::Ready { program, .. } => program,
        PythonCheck::Missing { detail } => return Err(Error::new(detail.clone())),
    };
    if skill::check(skill_dir).is_err() {
        skill::install(skill_dir)?;
    }
    let script = join(&join(skill_dir, "scripts"), "setup.py");
    let command = prepare_venv_command(program, &script, if custom_venv { Some(venv_path) } else { None });
    let done = platform::run(command, b"", SETUP_TIMEOUT, &|| false, false)?
        .ok_or_else(|| Error::new("setup.py did not finish"))?;
    if done.code != 0 {
        return Err(Error::new(format!(
            "setup.py exited with {}: {}",
            done.code,
            last_lines(&done.stderr, 6)
        )));
    }
    let stdout = String::from_utf8_lossy(&done.stdout);
    let reported_python = stdout
        .lines()
        .rev()
        .map(str::trim)
        .find(|line| !line.is_empty())
        .unwrap_or(venv_path)
        .to_string();
    let combined = format!("{}{}", String::from_utf8_lossy(&done.stderr), stdout);
    let access = if combined.contains("[setup] access ok:") || combined.contains("[setup] NO ACCESS:") {
        parse_model_access(&combined)
    } else {
        AccessCheck::Failed {
            detail: format!(
                "setup.py did not report model access: {}",
                last_lines(combined.as_bytes(), 4)
            ),
        }
    };
    Ok(VenvPreparation {
        detail: format!("ready at {reported_python}"),
        access,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::ffi::OsStr;

    fn assert_trusted(command: &Command) {
        let expected = trusted_working_directory();
        assert_eq!(command.get_current_dir(), Some(Path::new(&expected)));
        assert!(
            Path::new(&expected).is_dir(),
            "trusted directory {expected} does not exist"
        );
        if let Ok(current) = std::env::current_dir() {
            assert_ne!(command.get_current_dir(), Some(current.as_path()));
        }
        #[cfg(windows)]
        assert!(
            command
                .get_envs()
                .any(|(key, value)| key == OsStr::new("NoDefaultCurrentDirectoryInExePath")
                    && value == Some(OsStr::new("1")))
        );
    }

    #[test]
    fn setup_commands_use_a_trusted_working_directory_and_environment() {
        assert_trusted(&python_version_command("python"));
        assert_trusted(&setup_check_command(
            "python",
            "/skill/scripts/setup.py",
            "/venv/python",
        ));
        assert_trusted(&prepare_venv_command("python", "/skill/scripts/setup.py", None));
        assert_trusted(&prepare_venv_command(
            "python",
            "/skill/scripts/setup.py",
            Some("/custom/python"),
        ));
        let command = setup_check_command("python", "/skill/scripts/setup.py", "/venv/python");
        let args: Vec<&std::ffi::OsStr> = command.get_args().collect();
        assert!(args.contains(&OsStr::new("-P")), "{args:?}");
        let command = prepare_venv_command("python", "/skill/scripts/setup.py", None);
        let args: Vec<&std::ffi::OsStr> = command.get_args().collect();
        assert!(args.contains(&OsStr::new("-P")), "{args:?}");
    }
}
