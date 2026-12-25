//! Small file operations the runner repeats: writing a file by rename, so that it is never half written,
//! temporary folders, removal without following links, and JSON in the layout the Python runner wrote.

use std::fs;
use std::io;
use std::path::Path;
use std::sync::atomic::{AtomicU32, Ordering};
use std::time::{SystemTime, UNIX_EPOCH};

use crate::error::{Context, Error, Result};
use crate::platform;
use crate::stages::join;
use serde::Serialize;
use serde_json::ser::{PrettyFormatter, Serializer};

/// Writes `content` to `<path>.tmp` and renames it over `path`, making the folder first.
pub fn write_atomically(path: &str, content: &str) -> Result<()> {
    if let Some(parent) = Path::new(path).parent() {
        fs::create_dir_all(parent).context(|| format!("making {}", parent.display()))?;
    }
    let tmp = format!("{path}.tmp");
    fs::write(&tmp, content).context(|| format!("writing {tmp}"))?;
    fs::rename(&tmp, path).context(|| format!("renaming {tmp} to {path}"))
}

/// JSON indented by `indent` spaces, with text other than ASCII written as it is.
pub fn to_json(value: &impl Serialize, indent: usize) -> String {
    let indent = vec![b' '; indent];
    let mut out = Vec::new();
    let mut serializer = Serializer::with_formatter(&mut out, PrettyFormatter::with_indent(&indent));
    value
        .serialize(&mut serializer)
        .expect("values made of strings, numbers, lists and maps serialize");
    String::from_utf8(out).expect("serde_json writes UTF-8")
}

#[cfg(test)]
pub(crate) fn unique_name(prefix: &str) -> String {
    use std::sync::atomic::AtomicU64;

    static COUNTER: AtomicU64 = AtomicU64::new(0);
    let clock = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_nanos();
    format!(
        "{prefix}{}-{clock}-{}",
        std::process::id(),
        COUNTER.fetch_add(1, Ordering::Relaxed)
    )
}

static TEMP_COUNTER: AtomicU32 = AtomicU32::new(0);

/// A new folder in `parent`, readable by this user only. Making it fails rather than reuse what is there, a
/// link included.
pub fn make_temp_dir(parent: &str, prefix: &str) -> Result<String> {
    loop {
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map_or(0, |d| d.subsec_nanos());
        let count = TEMP_COUNTER.fetch_add(1, Ordering::Relaxed);
        let path = join(parent, &format!("{prefix}{}-{nanos}-{count}", std::process::id()));
        match platform::make_private_dir(&path) {
            Ok(()) => return Ok(path),
            Err(error) if error.kind() == io::ErrorKind::AlreadyExists => continue,
            Err(error) => return Err(Error::new(format!("making a folder in {parent}: {error}"))),
        }
    }
}

/// Neither a link in the folder nor a link in place of the folder is followed.
pub fn discard(job: &str) -> Result<()> {
    match fs::symlink_metadata(job) {
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(()),
        Err(error) => Err(error).context(|| format!("reading {job}")),
        Ok(metadata) if metadata.is_dir() => fs::remove_dir_all(job).context(|| format!("removing {job}")),
        Ok(_) => platform::remove_link(job).context(|| format!("removing {job}")),
    }
}

/// Moves a step's output over the job's, a folder over a folder. A link at the target is replaced, not followed.
pub fn replace(produced: &str, target: &str) -> Result<()> {
    match fs::symlink_metadata(target) {
        Ok(metadata) if metadata.is_dir() => fs::remove_dir_all(target).context(|| format!("removing {target}"))?,
        Ok(_) if Path::new(produced).is_dir() => {
            platform::remove_link(target).context(|| format!("removing {target}"))?
        }
        _ => {}
    }
    fs::rename(produced, target).context(|| format!("moving {produced} to {target}"))
}

/// Copies a program to `target` through a temporary name, taking a running installed program out of the way on
/// Windows. Copying a program to itself does nothing. `support_dir` holds leftovers of a running program.
pub fn place_program(source: &Path, target: &str, support_dir: &str) -> Result<()> {
    let _ = support_dir;
    if fs::canonicalize(source).ok() == fs::canonicalize(target).ok() {
        return Ok(());
    }
    if let Some(folder) = Path::new(target).parent() {
        fs::create_dir_all(folder).context(|| format!("making {}", folder.display()))?;
    }
    let tmp = format!("{target}.tmp");
    fs::copy(source, &tmp).context(|| format!("copying {} to {tmp}", source.display()))?;
    platform::set_executable(&tmp, true).context(|| format!("making {tmp} executable"))?;
    #[cfg(not(windows))]
    fs::rename(&tmp, target).context(|| format!("renaming {tmp} to {target}"))?;
    #[cfg(windows)]
    match fs::rename(&tmp, target) {
        Ok(()) => {}
        Err(error) if error.kind() == io::ErrorKind::PermissionDenied => {
            let _ = platform::remove_program(target, support_dir)?;
            fs::rename(&tmp, target).context(|| format!("renaming {tmp} to {target}"))?;
        }
        Err(error) => return Err(error).context(|| format!("renaming {tmp} to {target}")),
    }
    Ok(())
}

/// `path` without its final component, or an empty string when it has none.
pub fn parent(path: &str) -> String {
    Path::new(path)
        .parent()
        .map(|p| p.to_string_lossy().into_owned())
        .unwrap_or_default()
}

/// The final component of `path`, as text.
pub fn basename(path: &str) -> String {
    Path::new(path)
        .file_name()
        .map(|name| name.to_string_lossy().into_owned())
        .unwrap_or_default()
}
