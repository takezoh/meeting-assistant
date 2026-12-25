//! Builds the meeting-report skill in `skill/meeting-report` into the program, so that the runner and the skill
//! it runs come from the same checkout. Writes `skill_files.rs`, which `src/skill.rs` includes.

use std::fs;
use std::path::{Path, PathBuf};

const SKILL: &str = "skill/meeting-report";

fn main() {
    let root = Path::new(env!("CARGO_MANIFEST_DIR")).join(SKILL);
    // Cargo looks at everything under a folder named here.
    println!("cargo:rerun-if-changed={SKILL}");
    let windows = std::env::var("CARGO_CFG_TARGET_OS")
        .map(|os| os == "windows")
        .unwrap_or(false);
    let mut files = Vec::new();
    collect(&root, &root, &mut files, windows);
    files.sort();
    assert!(
        files.iter().any(|(path, _, _)| path == "SKILL.md"),
        "{SKILL}/SKILL.md is missing"
    );
    let mut out = String::from("pub const FILES: &[File] = &[\n");
    for (path, source, executable) in &files {
        out.push_str(&format!(
            "    File {{ path: {path:?}, content: include_bytes!({:?}), executable: {executable} }},\n",
            source.to_string_lossy()
        ));
    }
    out.push_str("];\n");
    let target = PathBuf::from(std::env::var("OUT_DIR").unwrap()).join("skill_files.rs");
    fs::write(target, out).unwrap();
}

/// Every file under `dir`, as its path relative to `root` with `/`, its absolute path and whether it is executable.
/// Python's caches and hidden files such as `.DS_Store` are not part of the skill.
fn collect(root: &Path, dir: &Path, files: &mut Vec<(String, PathBuf, bool)>, windows: bool) {
    for entry in fs::read_dir(dir).unwrap() {
        let entry = entry.unwrap();
        let name = entry.file_name().to_string_lossy().into_owned();
        if name.starts_with('.') || name == "__pycache__" || name.ends_with(".pyc") {
            continue;
        }
        let path = entry.path();
        let relative = path.strip_prefix(root).unwrap();
        let relative = relative
            .components()
            .map(|part| part.as_os_str().to_string_lossy())
            .collect::<Vec<_>>();
        if !windows && relative.join("/") == "references/windows-tools.md" {
            continue;
        }
        if entry.file_type().unwrap().is_dir() {
            collect(root, &path, files, windows);
        } else {
            files.push((relative.join("/"), path.clone(), executable(&path)));
        }
    }
}

#[cfg(unix)]
fn executable(path: &Path) -> bool {
    use std::os::unix::fs::PermissionsExt;
    fs::metadata(path).unwrap().permissions().mode() & 0o111 != 0
}

#[cfg(not(unix))]
fn executable(_: &Path) -> bool {
    false
}
