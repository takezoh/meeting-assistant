//! Confined Windows replacement scripts for the transcribe, generate and destination stages.

use std::ffi::OsString;
use std::fs;
use std::path::{Path, PathBuf};
use std::time::Duration;

use crate::error::{Context, Error, Result};
use crate::files;
use crate::platform::windows::confinement::{self, ConfinedCommand, GrantAccess, Profile, ProfileSid};
use crate::platform::windows::runtime::RuntimeLayout;
use crate::platform::windows::winfs;
use crate::platform::{Completed, ReadGrant};
use crate::setup::sha256_hex;
use crate::stages::join;

const SHELLS_AND_INTERPRETERS: &[&str] = &[
    "cmd.exe",
    "powershell.exe",
    "pwsh.exe",
    "bash.exe",
    "sh.exe",
    "zsh.exe",
    "wsl.exe",
    "cscript.exe",
    "wscript.exe",
    "python.exe",
    "pythonw.exe",
    "py.exe",
];
const REFUSED_EXTENSIONS: &[&str] = &["cmd", "bat", "ps1", "psm1", "com", "vbs", "js", "sh"];

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ScriptKind {
    NativeExe,
    PythonScript,
}

/// The profile replacement and generation runs use. In debug builds tests override it with a
/// temporary test profile; release builds always use the installation's production profile.
pub fn active_profile_name() -> String {
    #[cfg(debug_assertions)]
    {
        if let Some(name) = crate::platform::windows::test_profile_override() {
            return name;
        }
        if let Ok(name) = std::env::var("MMR_TEST_PROFILE") {
            let valid = name.starts_with("MeetingMinutesRunner.Test.")
                && name.len() <= 64
                && name
                    .chars()
                    .all(|character| character.is_ascii_alphanumeric() || matches!(character, '.' | '-' | '_'));
            if valid {
                return name;
            }
        }
    }
    crate::platform::windows::confinement::PRODUCTION_PROFILE_NAME.to_string()
}

/// Validates a configured replacement script before any recording is considered.
pub fn classify_script(stage_key: &str, script: &str) -> Result<(ScriptKind, String)> {
    if script.is_empty() || script.chars().any(char::is_control) {
        return Err(Error::new(format!("{stage_key}: invalid processing script path")));
    }
    let candidate = Path::new(script);
    if !winfs::is_local_drive_path(candidate) {
        return Err(Error::new(format!(
            "{stage_key}: {script} is not a local absolute drive path"
        )));
    }
    let exists = match fs::symlink_metadata(candidate) {
        Ok(_) => true,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => false,
        Err(error) => {
            return Err(error).context(|| format!("{stage_key}: reading {script}"));
        }
    };
    if !exists {
        let file_name = candidate
            .file_name()
            .map(|name| name.to_string_lossy().into_owned())
            .unwrap_or_default();
        if file_name.contains(char::is_whitespace) || file_name.contains(['"', '\'']) {
            return Err(Error::new(format!(
                "{stage_key}: command strings are refused; pass an explicit local .exe or .py path"
            )));
        }
        if let Some(extension) = candidate
            .extension()
            .map(|ext| ext.to_string_lossy().to_ascii_lowercase())
        {
            if REFUSED_EXTENSIONS.contains(&extension.as_str()) {
                return Err(Error::new(format!(
                    "{stage_key}: .{extension} files are refused; use a local .exe or .py file"
                )));
            }
            if extension == "py" || extension == "exe" {
                return Err(Error::new(format!("{stage_key}: script file {script} does not exist")));
            }
        }
        return Err(Error::new(format!(
            "{stage_key}: only an explicit local .exe or .py file is accepted, not {script}"
        )));
    }
    let info = winfs::info_of(candidate).map_err(|error| Error::new(format!("{stage_key}: {error}")))?;
    if info.is_reparse() {
        return Err(Error::new(format!("{stage_key}: {script} is a link or reparse point")));
    }
    if !info.is_regular() {
        return Err(Error::new(format!("{stage_key}: {script} is not a regular file")));
    }
    let basename = candidate
        .file_name()
        .map(|name| name.to_string_lossy().to_ascii_lowercase())
        .unwrap_or_default();
    if SHELLS_AND_INTERPRETERS.contains(&basename.as_str()) {
        return Err(Error::new(format!(
            "{stage_key}: {basename} is a shell or interpreter and is refused; use a local .exe or .py replacement script"
        )));
    }
    let extension = candidate
        .extension()
        .map(|ext| ext.to_string_lossy().to_ascii_lowercase())
        .unwrap_or_default();
    let kind = if extension == "exe" {
        ScriptKind::NativeExe
    } else if extension == "py" {
        ScriptKind::PythonScript
    } else if REFUSED_EXTENSIONS.contains(&extension.as_str()) {
        return Err(Error::new(format!(
            "{stage_key}: .{extension} files are refused; use a local .exe or .py file"
        )));
    } else {
        let prefix = winfs::read_prefix(candidate, 2).unwrap_or_default();
        if prefix == b"#!" {
            return Err(Error::new(format!(
                "{stage_key}: shebang scripts are refused on Windows; use a local .exe or .py file"
            )));
        }
        return Err(Error::new(format!(
            "{stage_key}: only an explicit local .exe or .py file is accepted, not {script}"
        )));
    };
    let canonical = winfs::canonical_local(candidate)?;
    Ok((kind, canonical.to_string_lossy().into_owned()))
}

/// Loads the profile replacement runs use. It must already exist; turning a lane on creates it.
pub fn active_profile() -> Result<Profile> {
    confinement::existing_profile(&active_profile_name())
}

/// Copies a validated replacement script into the attempt staging folder.
pub fn copy_script_to_attempt(stage_key: &str, script: &str, script_dir: &str) -> Result<(ScriptKind, String)> {
    let (kind, canonical) = classify_script(stage_key, script)?;
    let basename = Path::new(&canonical)
        .file_name()
        .ok_or_else(|| Error::new(format!("{stage_key}: script has no file name")))?;
    let target = join(script_dir, &basename.to_string_lossy());
    winfs::copy_file(Path::new(&canonical), Path::new(&target), false)?;
    Ok((kind, target))
}

fn source_description(index: usize, source: &ReadGrant) -> Result<String> {
    let (path, is_dir) = match source {
        ReadGrant::File(path) => (path, false),
        ReadGrant::Directory(path) => (path, true),
    };
    let info = winfs::info_of(path).map_err(|error| Error::new(format!("transcribe.read: {error}")))?;
    if info.is_reparse() {
        return Err(Error::new(format!(
            "transcribe.read: {} is a link or reparse point",
            path.display()
        )));
    }
    if is_dir && !info.is_dir() {
        return Err(Error::new(format!(
            "transcribe.read: {} is not a directory",
            path.display()
        )));
    }
    if !is_dir && !info.is_regular() {
        return Err(Error::new(format!(
            "transcribe.read: {} is not a regular file",
            path.display()
        )));
    }
    if !is_dir && info.links != 1 {
        return Err(Error::new(format!(
            "transcribe.read: {} is a hard link",
            path.display()
        )));
    }
    let canonical = winfs::canonical_local(path).map_err(|error| Error::new(format!("transcribe.read: {error}")))?;
    let kind = if is_dir { "d" } else { "f" };
    let tree = winfs::tree_identity(&canonical, true, &|_, _| false)
        .map_err(|error| Error::new(format!("transcribe.read: {error}")))?;
    Ok(format!("{index}\t{kind}\t{}\t{}\n", canonical.to_string_lossy(), tree))
}

struct TempGuard {
    path: String,
    armed: bool,
}

impl Drop for TempGuard {
    fn drop(&mut self) {
        if self.armed {
            let _ = fs::remove_dir_all(&self.path);
        }
    }
}

/// Makes read-only snapshots of transcribe read grants once per source identity.
pub fn snapshot_reads(staging_dir: &str, sources: &[ReadGrant]) -> Result<Option<String>> {
    if sources.is_empty() {
        return Ok(None);
    }
    let mut description = String::new();
    for (index, source) in sources.iter().enumerate() {
        description.push_str(&source_description(index, source)?);
    }
    let hash = sha256_hex(description.as_bytes())[..32].to_string();
    let parent = join(staging_dir, "transcribe-reads");
    let cache = join(&parent, &hash);
    match fs::symlink_metadata(&cache) {
        Ok(_) => {
            let info =
                winfs::info_of(Path::new(&cache)).map_err(|error| Error::new(format!("transcribe.read: {error}")))?;
            if info.is_reparse() || !info.is_dir() {
                return Err(Error::new(format!(
                    "transcribe.read: snapshot folder {cache} is not a plain directory"
                )));
            }
            return Ok(Some(cache));
        }
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
        Err(error) => return Err(error).context(|| format!("reading {cache}")),
    }
    fs::create_dir_all(&parent).context(|| format!("making {parent}"))?;
    let temp = files::make_temp_dir(&parent, ".tmp-")?;
    let mut guard = TempGuard {
        path: temp.clone(),
        armed: true,
    };
    let reads = join(&temp, "reads");
    fs::create_dir_all(&reads).context(|| format!("making {reads}"))?;
    for (index, source) in sources.iter().enumerate() {
        let index_dir = join(&reads, &index.to_string());
        fs::create_dir_all(&index_dir).context(|| format!("making {index_dir}"))?;
        let (path, is_dir) = match source {
            ReadGrant::File(path) => (path, false),
            ReadGrant::Directory(path) => (path, true),
        };
        let canonical =
            winfs::canonical_local(path).map_err(|error| Error::new(format!("transcribe.read: {error}")))?;
        let basename = canonical
            .file_name()
            .map(|name| name.to_string_lossy().into_owned())
            .filter(|name| !name.is_empty())
            .ok_or_else(|| Error::new(format!("transcribe.read: {} has no basename", path.display())))?;
        let target = join(&index_dir, &basename);
        if is_dir {
            winfs::copy_tree(&canonical, Path::new(&target), true, &|_, _| false)
                .map_err(|error| Error::new(format!("transcribe.read: {error}")))?;
        } else {
            winfs::copy_file(&canonical, Path::new(&target), true)
                .map_err(|error| Error::new(format!("transcribe.read: {error}")))?;
        }
    }
    match fs::rename(&temp, &cache) {
        Ok(()) => {
            guard.armed = false;
            Ok(Some(cache))
        }
        Err(error) => {
            if winfs::info_of(Path::new(&cache)).is_ok_and(|info| info.is_dir()) {
                Ok(Some(cache))
            } else {
                Err(error).context(|| format!("publishing the read snapshot {cache}"))
            }
        }
    }
}

/// Removes grants left on cached transcribe read snapshots by an earlier attempt or a crash.
pub(crate) fn revoke_snapshot_grants(staging_dir: &str, sid: &ProfileSid) -> Result<()> {
    let parent = join(staging_dir, "transcribe-reads");
    let entries = match fs::read_dir(&parent) {
        Ok(entries) => entries,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(()),
        Err(error) => return Err(error).context(|| format!("reading {parent}")),
    };
    for entry in entries {
        let entry = entry.context(|| format!("reading {parent}"))?;
        if entry.file_type().is_ok_and(|kind| kind.is_dir()) {
            confinement::remove_grant(&entry.path(), sid)?;
        }
    }
    Ok(())
}

/// Per-attempt grants on attempt staging folders and a read snapshot, removed on drop.
pub struct GrantGuard {
    sid: ProfileSid,
    folders: Vec<PathBuf>,
}

impl GrantGuard {
    pub fn apply(sid: &ProfileSid, reads: &[String], writes: &[String]) -> Result<GrantGuard> {
        let mut guard = GrantGuard {
            sid: sid.clone(),
            folders: Vec::new(),
        };
        for (folder, access) in reads
            .iter()
            .map(|folder| (folder, GrantAccess::ReadExecute))
            .chain(writes.iter().map(|folder| (folder, GrantAccess::ReadWriteCreateDelete)))
        {
            let path = PathBuf::from(folder);
            confinement::add_grant(&path, sid, access)?;
            guard.folders.push(path);
        }
        Ok(guard)
    }
}

impl Drop for GrantGuard {
    fn drop(&mut self) {
        for folder in &self.folders {
            let _ = confinement::remove_grant(folder, &self.sid);
        }
    }
}

fn add_environment(environment: &mut Vec<(OsString, OsString)>, key: &str, value: &str) {
    let present = environment
        .iter()
        .any(|(existing, _)| existing.to_string_lossy().eq_ignore_ascii_case(key));
    if !present {
        environment.push((OsString::from(key), OsString::from(value)));
    }
}

#[allow(clippy::too_many_arguments)]
pub fn run_confined_script(
    profile: &Profile,
    layout: &RuntimeLayout,
    kind: ScriptKind,
    staged_script: &str,
    working_directory: &str,
    mut environment: Vec<(OsString, OsString)>,
    input: &[u8],
    timeout: Duration,
    should_stop: &dyn Fn() -> bool,
    network: bool,
) -> Result<Option<Completed>> {
    let capabilities = if network {
        confinement::Capabilities::InternetClient
    } else {
        confinement::Capabilities::None
    };
    let media = Path::new(&layout.ffmpeg_bin)
        .parent()
        .map(|folder| folder.to_string_lossy().into_owned())
        .unwrap_or_default();
    if !media.is_empty() {
        add_environment(&mut environment, "PATH", &media);
    }
    let (program, arguments) = match kind {
        ScriptKind::PythonScript => (
            PathBuf::from(&layout.venv_python),
            vec![
                OsString::from("-B"),
                OsString::from("-E"),
                OsString::from("-s"),
                OsString::from("-X"),
                OsString::from("utf8"),
                OsString::from(staged_script),
            ],
        ),
        ScriptKind::NativeExe => (PathBuf::from(staged_script), Vec::new()),
    };
    profile.empty_folder()?;
    let command = ConfinedCommand {
        program,
        arguments,
        working_directory: PathBuf::from(working_directory),
        environment,
    };
    confinement::run_confined_with_capabilities(profile, &command, input, timeout, should_stop, capabilities)
}
