//! The meeting-report skill, built into the program from `skill/meeting-report`, so that the runner and the skill
//! it runs are the same version. `install` writes it to [`crate::platform::installed_skill`]; stage 1 runs its
//! scripts there and stage 2 reads it there.

use std::fs;
use std::io;
use std::path::Path;

use crate::error::{Context, Error, Result};
use crate::platform;
use crate::stages::join;

/// One file of the skill: its path inside the skill with `/`, its content, and whether it is executable.
pub struct File {
    pub path: &'static str,
    pub content: &'static [u8],
    pub executable: bool,
}

// `pub const FILES: &[File]`, written by build.rs.
include!(concat!(env!("OUT_DIR"), "/skill_files.rs"));

/// A file of the skill on disk: its slash-separated relative path joined with native separators.
fn location(dir: &str, relative: &str) -> String {
    relative
        .split('/')
        .fold(dir.to_string(), |path, part| join(&path, part))
}

/// Replaces the skill in `dir` with the one this program carries. The new skill is written beside it first, so
/// that a failure leaves the old one whole.
pub fn install(dir: &str) -> Result<()> {
    let fresh = format!("{dir}.new");
    let old = format!("{dir}.old");
    remove(&fresh)?;
    remove(&old)?;
    write(&fresh)?;
    if fs::symlink_metadata(dir).is_ok() {
        fs::rename(dir, &old).context(|| format!("renaming {dir} to {old}"))?;
    }
    fs::rename(&fresh, dir).context(|| format!("renaming {fresh} to {dir}"))?;
    remove(&old)
}

fn write(dir: &str) -> Result<()> {
    for file in FILES {
        let path = location(dir, file.path);
        if let Some(folder) = Path::new(&path).parent() {
            fs::create_dir_all(folder).context(|| format!("making {}", folder.display()))?;
        }
        fs::write(&path, file.content).context(|| format!("writing {path}"))?;
        platform::set_executable(&path, file.executable).context(|| format!("setting the mode of {path}"))?;
    }
    Ok(())
}

/// Removes `dir`, or the link or file in its place, without following links. Nothing there is fine.
pub fn remove(dir: &str) -> Result<()> {
    let result = match fs::symlink_metadata(dir) {
        Ok(metadata) if metadata.is_dir() => fs::remove_dir_all(dir),
        Ok(_) => platform::remove_link(dir),
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(()),
        Err(error) => Err(error),
    };
    result.context(|| format!("removing {dir}"))
}

/// Refuses a skill in `dir` that is missing or differs from the one this program carries in any of its files.
/// Files the skill does not have, such as Python's caches, are left out of the comparison.
pub fn check(dir: &str) -> Result<()> {
    for file in FILES {
        let path = location(dir, file.path);
        let same = fs::symlink_metadata(&path).is_ok_and(|metadata| metadata.is_file())
            && fs::read(&path).is_ok_and(|content| content == file.content);
        if !same {
            return Err(Error::new(format!(
                "the meeting-report skill in {dir} is missing or is not the one this program was built with \
                 ({} differs); run `meeting-minutes-runner install`",
                file.path
            )));
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_skill_is_built_in_with_its_scripts() {
        let paths: Vec<&str> = FILES.iter().map(|file| file.path).collect();
        for path in [
            "SKILL.md",
            "scripts/probe.py",
            "scripts/transcribe.py",
            "scripts/build_html.py",
        ] {
            assert!(paths.contains(&path), "{path} is not built in: {paths:?}");
        }
        assert!(
            paths
                .iter()
                .all(|path| !path.contains("__pycache__") && !path.contains('\\'))
        );
    }
}
