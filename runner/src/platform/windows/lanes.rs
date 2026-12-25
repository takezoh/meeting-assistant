//! The Windows container lane: one installation profile, runner-owned runtime copies, read grants
//! on the runtime and the installed skill, and the offline self-check pass record.
//!
//! A lane is needed when minutes are wanted (`generate: true`) or `processing.toml` names a
//! replacement script. Turning a lane on runs the steps in order; turning the last lane off removes
//! every artifact the lane owns.

use std::fs;
use std::path::Path;
use std::process::Command;
use std::time::Duration;

use crate::config::Config;
use crate::error::{Context, Error, Result};
use crate::files;
use crate::platform::windows::confinement::{self, GrantAccess};
use crate::platform::windows::gate::{self, SelfCheckRecord};
use crate::platform::windows::replacements;
use crate::platform::windows::runtime::{self, RuntimeSources};
use crate::skill;
use crate::stages::join;

/// Whether `processing.toml` beside the settings names a replacement script for any stage.
///
/// The file is read with the same installed loader (`load_config.py`, using `tomllib`) that runs
/// use, with `-B` so `setup --check` stays read-only. Any form the loader accepts, including
/// inline tables and dotted keys, is recognised. A file that exists but cannot be read because
/// the settings, skill or venv are missing, or because the TOML is invalid, is an error so setup
/// reports the lane as not prepared instead of ready.
pub fn processing_has_replacement(config_path: &str) -> Result<bool> {
    let path = Path::new(config_path).with_file_name("processing.toml");
    let metadata = match fs::symlink_metadata(&path) {
        Ok(metadata) => metadata,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(false),
        Err(error) => return Err(error).context(|| format!("reading {}", path.display()))?,
    };
    if !metadata.is_file() || metadata.len() > 1024 * 1024 {
        return Err(Error::new(format!(
            "processing.toml must be a regular file no larger than 1 MiB: {}",
            path.display()
        )));
    }
    let config = Config::load(config_path).map_err(|error| {
        Error::new(format!(
            "reading settings for processing.toml replacement check failed: {error}"
        ))
    })?;
    let python = &config.venv_python;
    if !Path::new(python).is_absolute() {
        return Err(Error::new("venv_python must be absolute"));
    }
    let skill = crate::platform::installed_skill();
    let loader = join(&join(&skill, "processing"), "load_config.py");
    if !Path::new(&loader).is_file() {
        return Err(Error::new(format!(
            "the processing configuration loader is missing at {loader}; run setup to install the runner and its skill"
        )));
    }
    if !Path::new(python).is_file() {
        return Err(Error::new(format!(
            "the skill's venv Python {python} was not found; finish the venv setup"
        )));
    }
    let mut command = Command::new(python);
    command
        .args(["-B"])
        .args(crate::platform::PYTHON_FLAGS)
        .arg(&loader)
        .arg(&path)
        .env("PYTHONDONTWRITEBYTECODE", "1")
        .env("NoDefaultCurrentDirectoryInExePath", "1");
    let completed = crate::platform::run(command, b"", Duration::from_secs(15), &|| false, false)
        .map_err(|error| Error::new(format!("reading processing.toml failed: {error}")))?
        .ok_or_else(|| Error::new("reading processing.toml did not finish"))?;
    if completed.code != 0 {
        return Err(Error::new(format!(
            "processing.toml: {}",
            String::from_utf8_lossy(&completed.stderr)
                .chars()
                .take(1000)
                .collect::<String>()
        )));
    }
    let value: serde_json::Value = serde_json::from_slice(&completed.stdout)
        .map_err(|error| Error::new(format!("reading processing.toml output failed: {error}")))?;
    Ok(loaded_has_replacement(&value))
}

fn loaded_has_replacement(value: &serde_json::Value) -> bool {
    ["transcribe", "generate", "destination", "files"].iter().any(|stage| {
        value
            .get(*stage)
            .and_then(|stage| stage.get("script"))
            .is_some_and(|script| match script {
                serde_json::Value::Null => false,
                serde_json::Value::String(text) => !text.is_empty(),
                _ => true,
            })
    })
}

fn lane_ready(support: &str, skill_dir: &str, profile_name: &str) -> bool {
    confinement::profile_present(profile_name).unwrap_or(false)
        && runtime::current_layout(support).is_ok()
        && gate::require_passed(support).is_ok()
        && skill::check(skill_dir).is_ok()
}

/// Ensures the installation's container lane is ready. A ready lane only re-applies its
/// idempotent read grants; otherwise it runs create profile, provision runtime, grant, self-check,
/// record in that order, rolling every artifact back on failure.
pub fn ensure(support_dir: &str, skill_dir: &str, sources: &RuntimeSources) -> Result<String> {
    let name = replacements::active_profile_name();
    if lane_ready(support_dir, skill_dir, &name) {
        return apply_ready_grants(support_dir, skill_dir, &name);
    }
    let result = (|| -> Result<String> {
        let profile = confinement::create_profile(&name)
            .map_err(|error| Error::new(format!("creating the AppContainer profile failed: {error}")))?;
        let layout = runtime::provision(support_dir, sources)
            .map_err(|error| Error::new(format!("provisioning the confined runtime failed: {error}")))?;
        let sid = profile.sid();
        runtime::grant_read(&layout, sid)
            .map_err(|error| Error::new(format!("granting read access to the runtime failed: {error}")))?;
        confinement::add_grant(Path::new(skill_dir), sid, GrantAccess::ReadExecute)
            .map_err(|error| Error::new(format!("granting read access to the installed skill failed: {error}")))?;
        let check = confinement::self_check()
            .map_err(|error| Error::new(format!("running the offline self-check failed: {error}")))?;
        if !check.passed {
            return Err(Error::new(format!(
                "the offline self-check failed: {}",
                check.failures.join("; ")
            )));
        }
        let record = SelfCheckRecord::current_pass().map_err(|error| {
            Error::new(format!(
                "reading the Windows build for the self-check record failed: {error}"
            ))
        })?;
        gate::write_record(support_dir, &record)
            .map_err(|error| Error::new(format!("writing the self-check pass record failed: {error}")))?;
        Ok(format!(
            "AppContainer profile {name}, confined runtime copies and offline self-check pass record are ready"
        ))
    })();
    if let Err(error) = result {
        return Err(rollback_error(support_dir, skill_dir, error));
    }
    result
}

fn apply_ready_grants(support_dir: &str, skill_dir: &str, name: &str) -> Result<String> {
    let result = (|| -> Result<String> {
        let profile = confinement::existing_profile(name)?;
        let layout = runtime::current_layout(support_dir)?;
        runtime::grant_read(&layout, profile.sid())?;
        confinement::add_grant(Path::new(skill_dir), profile.sid(), GrantAccess::ReadExecute)?;
        Ok(format!(
            "AppContainer profile {name}, confined runtime copies and offline self-check pass record are ready"
        ))
    })();
    match result {
        Ok(detail) => Ok(detail),
        Err(error) => Err(rollback_error(support_dir, skill_dir, error)),
    }
}

fn rollback_error(support_dir: &str, skill_dir: &str, error: Error) -> Error {
    match remove_all(support_dir, skill_dir) {
        Ok(_) => error,
        Err(cleanup) => Error::new(format!(
            "{error}; removing the failed container lane state also failed: {cleanup}"
        )),
    }
}

/// Removes the installation profile, its read grants, the runtime copies and the pass record.
/// Does nothing when none of them exists, so a transcription-only setup changes nothing.
pub fn remove_all_if_present(support_dir: &str, skill_dir: &str) -> Result<bool> {
    remove_all(support_dir, skill_dir)
}

fn remove_all(support_dir: &str, skill_dir: &str) -> Result<bool> {
    let name = replacements::active_profile_name();
    let confined = runtime::confined_root(support_dir);
    let record = gate::record_path(support_dir);
    let failure = gate::failure_path(support_dir);
    let profile_present = confinement::profile_present(&name)?;
    let confined_present = fs::symlink_metadata(&confined).is_ok();
    let record_present = fs::symlink_metadata(&record).is_ok();
    let failure_present = fs::symlink_metadata(&failure).is_ok();
    if !profile_present && !confined_present && !record_present && !failure_present {
        return Ok(false);
    }
    let sid = confinement::derive_profile_sid(&name)?;
    let mut errors: Vec<String> = Vec::new();
    if Path::new(skill_dir).is_dir()
        && let Err(error) = confinement::remove_grant(Path::new(skill_dir), &sid)
    {
        errors.push(format!("removing the skill read grant failed: {error}"));
    }
    if let Ok(metadata) = fs::symlink_metadata(&confined)
        && metadata.is_dir()
        && let Ok(entries) = fs::read_dir(&confined)
    {
        for entry in entries.flatten() {
            let path = entry.path();
            if path.is_dir()
                && let Err(error) = confinement::remove_grant(&path, &sid)
            {
                errors.push(format!(
                    "removing the runtime read grant from {} failed: {error}",
                    path.display()
                ));
            }
        }
    }
    if let Err(error) = files::discard(&confined) {
        errors.push(format!("removing the runtime copies failed: {error}"));
    }
    match fs::symlink_metadata(&record) {
        Ok(metadata) if metadata.is_dir() => {
            errors.push(format!("the self-check record path {record} is a folder"));
        }
        Ok(_) => {
            if let Err(error) = fs::remove_file(&record) {
                errors.push(format!("removing the self-check record failed: {error}"));
            }
        }
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
        Err(error) => errors.push(format!("reading the self-check record {record} failed: {error}")),
    }
    match fs::symlink_metadata(&failure) {
        Ok(metadata) if metadata.is_dir() => {
            errors.push(format!("the self-check failure record path {failure} is a folder"));
        }
        Ok(_) => {
            if let Err(error) = fs::remove_file(&failure) {
                errors.push(format!("removing the self-check failure record failed: {error}"));
            }
        }
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
        Err(error) => errors.push(format!(
            "reading the self-check failure record {failure} failed: {error}"
        )),
    }
    if let Err(error) = confinement::delete_profile(&name) {
        errors.push(format!("deleting the AppContainer profile failed: {error}"));
    }
    if errors.is_empty() {
        Ok(true)
    } else {
        Err(Error::new(errors.join("; ")))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn temp(name: &str) -> String {
        let path = std::env::temp_dir().join(files::unique_name(name));
        fs::create_dir_all(&path).unwrap();
        path.to_string_lossy().into_owned()
    }

    #[test]
    fn loaded_processing_recognises_stage_scripts_in_any_toml_form() {
        let cases = [
            (serde_json::json!({"script": "./top.py"}), false),
            (serde_json::json!({"transcribe": {"script": ""}}), false),
            (serde_json::json!({"transcribe": {"script": null}}), false),
            (
                serde_json::json!({"generate": {"settings": {"script": "./x.py"}}}),
                false,
            ),
            (serde_json::json!({"destination": {"script": "./route.py"}}), true),
            (serde_json::json!({"transcribe": {"script": "./inline.py"}}), true),
            (serde_json::json!({"generate": {"script": 42}}), true),
            (serde_json::json!({"files": {"script": "./after.py"}}), true),
            (serde_json::json!({"files": {"settings": {"x": 1}}}), false),
        ];
        for (value, expected) in cases {
            assert_eq!(loaded_has_replacement(&value), expected, "{value}");
        }
    }

    #[test]
    fn files_script_alone_requires_the_windows_replacement_lane() {
        assert!(loaded_has_replacement(
            &serde_json::json!({"files": {"script": "./after.py"}})
        ));
        let processing: crate::config::ProcessingConfig =
            serde_json::from_value(serde_json::json!({"files": {"script": "./after.py"}})).unwrap();
        assert_eq!(processing.replacement_key().as_deref(), Some("files.script"));
        assert!(processing.has_replacement());
    }

    #[test]
    fn removing_a_lone_profile_deletes_it() {
        let root = temp("mmr-lanes-lone-profile-");
        let support = Path::new(&root).join("support");
        let skill = Path::new(&root).join("skill");
        fs::create_dir_all(&skill).unwrap();
        let nanos = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap_or_default()
            .as_nanos()
            % 1_000_000_000;
        let name = format!("MeetingMinutesRunner.Test.lanes.{}.{}", std::process::id(), nanos);
        struct Guard(String);
        impl Drop for Guard {
            fn drop(&mut self) {
                let _ = confinement::delete_profile(&self.0);
            }
        }
        let _guard = Guard(name.clone());
        confinement::create_profile(&name).unwrap();
        let removed = crate::platform::windows::with_test_installation(&support.to_string_lossy(), &name, || {
            remove_all_if_present(&support.to_string_lossy(), &skill.to_string_lossy())
        })
        .unwrap();
        assert!(removed, "removing a lone profile was reported as nothing to do");
        assert!(
            !confinement::profile_present(&name).unwrap(),
            "the lone profile was left behind"
        );
        let _ = fs::remove_dir_all(root);
    }

    #[test]
    fn a_ready_path_grant_failure_rolls_the_lane_back() {
        let root = temp("mmr-lanes-ready-rollback-");
        let support = Path::new(&root).join("support");
        let skill_file = Path::new(&root).join("not-a-skill-folder");
        fs::write(&skill_file, b"not a folder").unwrap();
        let support_text = support.to_string_lossy().into_owned();
        let skill_text = skill_file.to_string_lossy().into_owned();
        let nanos = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap_or_default()
            .as_nanos()
            % 1_000_000_000;
        let name = format!("MeetingMinutesRunner.Test.lanes.ready.{}.{}", std::process::id(), nanos);
        struct Guard(String);
        impl Drop for Guard {
            fn drop(&mut self) {
                let _ = confinement::delete_profile(&self.0);
            }
        }
        let _guard = Guard(name.clone());
        confinement::create_profile(&name).unwrap();
        let revision = "rev";
        let rev_root_text = join(&runtime::confined_root(&support_text), revision);
        let rev_root = Path::new(&rev_root_text);
        let python_base = rev_root.join("python");
        let venv_python = rev_root
            .join("meeting-report")
            .join("venv")
            .join("Scripts")
            .join("python.exe");
        let ffmpeg_bin = rev_root.join("media").join("ffmpeg.exe");
        let ffprobe_bin = rev_root.join("media").join("ffprobe.exe");
        for path in [
            python_base.join("python.exe"),
            venv_python.clone(),
            ffmpeg_bin.clone(),
            ffprobe_bin.clone(),
        ] {
            fs::create_dir_all(path.parent().unwrap()).unwrap();
            fs::write(path, b"stub").unwrap();
        }
        let layout = runtime::RuntimeLayout {
            python_base: python_base.to_string_lossy().into_owned(),
            venv_python: venv_python.to_string_lossy().into_owned(),
            ffmpeg_bin: ffmpeg_bin.to_string_lossy().into_owned(),
            ffprobe_bin: ffprobe_bin.to_string_lossy().into_owned(),
            source_identities: Vec::new(),
            revision: revision.into(),
        };
        let manifest = runtime::RuntimeManifest {
            schema: runtime::SCHEMA,
            runner_version: env!("CARGO_PKG_VERSION").into(),
            layout,
        };
        fs::write(
            rev_root.join(runtime::MANIFEST),
            serde_json::to_string_pretty(&manifest).unwrap(),
        )
        .unwrap();
        gate::write_record(&support_text, &SelfCheckRecord::current_pass().unwrap()).unwrap();
        let result = crate::platform::windows::with_test_installation(&support_text, &name, || {
            apply_ready_grants(&support_text, &skill_text, &name)
        });
        assert!(result.is_err(), "granting a non-folder skill unexpectedly succeeded");
        assert!(
            !confinement::profile_present(&name).unwrap(),
            "the profile stayed after the ready-path grant failure"
        );
        assert!(!support.join("confined").exists(), "the runtime copies stayed");
        assert!(
            !Path::new(&gate::record_path(&support_text)).exists(),
            "the record stayed"
        );
        let _ = fs::remove_dir_all(root);
    }

    #[test]
    fn removing_an_absent_lane_changes_nothing() {
        let root = temp("mmr-lanes-absent-");
        let support = Path::new(&root).join("support");
        let skill = Path::new(&root).join("skill");
        fs::create_dir_all(&skill).unwrap();
        let before = fs::metadata(&skill).unwrap().modified().unwrap();
        let nanos = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap_or_default()
            .as_nanos()
            % 1_000_000_000;
        let profile = format!(
            "MeetingMinutesRunner.Test.lanes.absent.{}.{}",
            std::process::id(),
            nanos
        );
        let removed = crate::platform::windows::with_test_installation(&support.to_string_lossy(), &profile, || {
            remove_all_if_present(&support.to_string_lossy(), &skill.to_string_lossy())
        })
        .unwrap();
        assert!(!removed);
        assert_eq!(fs::metadata(&skill).unwrap().modified().unwrap(), before);
        assert!(!support.exists());
        let _ = fs::remove_dir_all(root);
    }
}
