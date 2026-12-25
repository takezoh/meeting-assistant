//! The runner-owned copies of Python, ffmpeg and ffprobe that confined processes read.
//!
//! The copies live under `%LOCALAPPDATA%\MeetingMinutesRunner\confined\<revision>\`. A revision is
//! identified by the identities of its sources and is published with a manifest written last.

use std::collections::{BTreeMap, BTreeSet, VecDeque};
use std::ffi::OsString;
use std::fs;
use std::io;
use std::path::{Component, Path, PathBuf};
use std::process::Command;
use std::time::{Duration, SystemTime};

use serde::{Deserialize, Serialize};

use crate::error::{Context, Error, Result};
use crate::files;
use crate::log;
use crate::platform::windows::confinement::{self, ConfinedCommand, GrantAccess, ProfileSid};
use crate::platform::windows::winfs;
use crate::setup::sha256_hex;
use crate::stages::join;

/// The manifest file inside one revision folder. Its presence makes the revision usable.
pub const MANIFEST: &str = "manifest.json";
/// The manifest layout version.
pub const SCHEMA: u32 = 1;
const REQUIRED: &[&str] = &["numpy", "pillow", "scipy", "pykakasi"];
const BUILD_TIMEOUT: Duration = Duration::from_secs(180);
const PIP_TIMEOUT: Duration = Duration::from_secs(15 * 60);
const VALIDATION_TIMEOUT: Duration = Duration::from_secs(120);

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SourceIdentity {
    pub role: String,
    pub path: String,
    pub size: u64,
    pub mtime: u64,
    pub file_id: String,
}

/// Where the runner-owned copies of one revision are.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RuntimeLayout {
    /// The copied Python base folder, holding `python.exe`, its DLLs and standard library.
    pub python_base: String,
    /// The confined skill venv's Python, built on the copied base.
    pub venv_python: String,
    pub ffmpeg_bin: String,
    pub ffprobe_bin: String,
    pub source_identities: Vec<SourceIdentity>,
    pub revision: String,
}

/// The manifest published last in a revision folder.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RuntimeManifest {
    pub schema: u32,
    pub runner_version: String,
    pub layout: RuntimeLayout,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RuntimeSources {
    /// The skill's existing venv python; its `pyvenv.cfg` names the Python base it was built on.
    pub skill_venv_python: String,
    pub ffmpeg: String,
    pub ffprobe: String,
}

/// The `confined` folder below an installation's support folder.
pub fn confined_root(support_dir: &str) -> String {
    join(support_dir, "confined")
}

struct TempDir(PathBuf);

impl TempDir {
    fn new(prefix: &str) -> Result<TempDir> {
        let base = std::env::temp_dir().to_string_lossy().into_owned();
        Ok(TempDir(PathBuf::from(files::make_temp_dir(&base, prefix)?)))
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

fn last_text(bytes: &[u8]) -> String {
    String::from_utf8_lossy(bytes)
        .chars()
        .rev()
        .take(1000)
        .collect::<String>()
        .chars()
        .rev()
        .collect()
}

/// Runs a trusted local program with temporary local folders and a time limit.
fn run_unconfined(program: &Path, args: &[&str], timeout: Duration, cwd: Option<&Path>) -> Result<super::Completed> {
    let scratch = TempDir::new("mmr-runtime-")?;
    let home = scratch.0.join("home");
    let local = scratch.0.join("local");
    let temp = scratch.0.join("temp");
    for folder in [&home, &local, &temp] {
        fs::create_dir_all(folder).context(|| format!("making {}", folder.display()))?;
    }
    let system_root = std::env::var_os("SystemRoot").unwrap_or_else(|| OsString::from(r"C:\Windows"));
    let mut command = Command::new(program);
    command.args(args);
    if let Some(cwd) = cwd {
        command.current_dir(cwd);
    }
    command
        .env_clear()
        .env("SystemRoot", &system_root)
        .env("PATH", Path::new(&system_root).join("System32"))
        .env("USERPROFILE", &home)
        .env("HOME", &home)
        .env("LOCALAPPDATA", &local)
        .env("TEMP", &temp)
        .env("TMP", &temp)
        .env("PYTHONUTF8", "1")
        .env("PYTHONDONTWRITEBYTECODE", "1")
        .env("PYTHONNOUSERSITE", "1")
        .env("NoDefaultCurrentDirectoryInExePath", "1");
    let done = crate::platform::run(command, b"", timeout, &|| false, false)?
        .ok_or_else(|| Error::new(format!("{} did not finish", program.display())))?;
    if done.code != 0 {
        return Err(Error::new(format!(
            "{} exited with {}: {}",
            program.display(),
            done.code,
            last_text(&done.stderr)
        )));
    }
    Ok(done)
}

fn python_version(python: &Path) -> Result<(u32, u32, u32)> {
    if !winfs::info_of(python)?.is_regular() {
        return Err(Error::new(format!(
            "{} is not a regular Python executable",
            python.display()
        )));
    }
    let done = run_unconfined(
        python,
        &["-I", "-c", "import sys; print('%d.%d.%d' % sys.version_info[:3])"],
        Duration::from_secs(30),
        python.parent(),
    )?;
    let text = String::from_utf8_lossy(&done.stdout);
    let line = text
        .lines()
        .rev()
        .map(str::trim)
        .find(|line| !line.is_empty())
        .unwrap_or("");
    let parts: Vec<u32> = line.split('.').filter_map(|part| part.parse().ok()).collect();
    if parts.len() < 3 {
        return Err(Error::new(format!(
            "{} reported an invalid version {line:?}",
            python.display()
        )));
    }
    Ok((parts[0], parts[1], parts[2]))
}

fn pyvenv_config(venv_dir: &Path) -> Result<BTreeMap<String, String>> {
    let path = venv_dir.join("pyvenv.cfg");
    let text = fs::read_to_string(&path).context(|| format!("reading {}", path.display()))?;
    let mut values = BTreeMap::new();
    for line in text.lines() {
        if let Some((key, value)) = line.split_once('=') {
            values.insert(key.trim().to_string(), value.trim().to_string());
        }
    }
    Ok(values)
}

fn version_parts(version: &str) -> Option<(u32, u32)> {
    let mut parts = version.trim().split('.');
    let major = parts.next()?.parse().ok()?;
    let minor = parts
        .next()?
        .chars()
        .take_while(char::is_ascii_digit)
        .collect::<String>();
    Some((major, minor.parse().ok()?))
}

#[derive(Clone)]
struct Distribution {
    normalized: String,
    name: String,
    version: String,
    metadata: String,
    dist_info: PathBuf,
}

fn normalize_name(name: &str) -> String {
    name.to_ascii_lowercase().replace(['_', '.'], "-")
}

fn distributions(site_packages: &Path) -> Result<BTreeMap<String, Distribution>> {
    let mut found = BTreeMap::new();
    let entries = fs::read_dir(site_packages).context(|| format!("reading {}", site_packages.display()))?;
    for entry in entries {
        let entry = entry.context(|| format!("reading {}", site_packages.display()))?;
        let file_name = entry.file_name().to_string_lossy().into_owned();
        if !file_name.ends_with(".dist-info") {
            continue;
        }
        let dist_info = entry.path();
        if !winfs::info_of(&dist_info)?.is_dir() {
            continue;
        }
        let metadata_path = dist_info.join("METADATA");
        let metadata = fs::read_to_string(&metadata_path).context(|| format!("reading {}", metadata_path.display()))?;
        let field = |name: &str| {
            metadata
                .lines()
                .find_map(|line| line.strip_prefix(name).map(str::trim))
                .map(str::to_string)
        };
        let name = field("Name:").unwrap_or_else(|| {
            file_name
                .trim_end_matches(".dist-info")
                .split('-')
                .next()
                .unwrap_or("")
                .to_string()
        });
        let version = field("Version:").unwrap_or_default();
        let normalized = normalize_name(&name);
        found.insert(
            normalized.clone(),
            Distribution {
                normalized,
                name,
                version,
                metadata,
                dist_info,
            },
        );
    }
    Ok(found)
}

#[derive(Clone)]
enum Token {
    Ident(String),
    Str(String),
    Op(String),
    LParen,
    RParen,
    And,
    Or,
    Not,
    In,
}

fn tokenize_marker(marker: &str) -> Result<Vec<Token>> {
    let mut tokens = Vec::new();
    let chars: Vec<char> = marker.chars().collect();
    let mut at = 0;
    while at < chars.len() {
        let c = chars[at];
        if c.is_whitespace() {
            at += 1;
        } else if c == '(' {
            tokens.push(Token::LParen);
            at += 1;
        } else if c == ')' {
            tokens.push(Token::RParen);
            at += 1;
        } else if c == '"' || c == '\'' {
            let quote = c;
            at += 1;
            let mut text = String::new();
            while at < chars.len() && chars[at] != quote {
                if chars[at] == '\\' && at + 1 < chars.len() {
                    at += 1;
                }
                text.push(chars[at]);
                at += 1;
            }
            if at >= chars.len() {
                return Err(Error::new(format!("unclosed string in marker {marker:?}")));
            }
            at += 1;
            tokens.push(Token::Str(text));
        } else if matches!(c, '=' | '!' | '<' | '>' | '~') {
            let mut op = c.to_string();
            at += 1;
            if at < chars.len() && chars[at] == '=' {
                op.push('=');
                at += 1;
            }
            tokens.push(Token::Op(op));
        } else if c.is_ascii_alphabetic() || c == '_' {
            let start = at;
            while at < chars.len() && (chars[at].is_ascii_alphanumeric() || chars[at] == '_' || chars[at] == '.') {
                at += 1;
            }
            let word: String = chars[start..at].iter().collect();
            match word.as_str() {
                "and" => tokens.push(Token::And),
                "or" => tokens.push(Token::Or),
                "not" => tokens.push(Token::Not),
                "in" => tokens.push(Token::In),
                _ => tokens.push(Token::Ident(word)),
            }
        } else {
            return Err(Error::new(format!("unexpected character {c:?} in marker {marker:?}")));
        }
    }
    Ok(tokens)
}

struct MarkerParser<'a> {
    tokens: &'a [Token],
    at: usize,
    version: &'a str,
}

impl MarkerParser<'_> {
    fn peek(&self) -> Option<&Token> {
        self.tokens.get(self.at)
    }

    fn next(&mut self) -> Option<&Token> {
        let token = self.tokens.get(self.at);
        if token.is_some() {
            self.at += 1;
        }
        token
    }

    fn parse_or(&mut self) -> Result<bool> {
        let mut value = self.parse_and()?;
        while matches!(self.peek(), Some(Token::Or)) {
            self.next();
            let right = self.parse_and()?;
            value = value || right;
        }
        Ok(value)
    }

    fn parse_and(&mut self) -> Result<bool> {
        let mut value = self.parse_atom()?;
        while matches!(self.peek(), Some(Token::And)) {
            self.next();
            let right = self.parse_atom()?;
            value = value && right;
        }
        Ok(value)
    }

    fn parse_atom(&mut self) -> Result<bool> {
        match self.next().cloned() {
            Some(Token::LParen) => {
                let value = self.parse_or()?;
                if !matches!(self.next(), Some(Token::RParen)) {
                    return Err(Error::new("unclosed parenthesis in marker"));
                }
                Ok(value)
            }
            Some(Token::Ident(variable)) => {
                let mut negated = false;
                let operator = match self.next().cloned() {
                    Some(Token::Op(op)) => op,
                    Some(Token::Not) => {
                        negated = matches!(self.next(), Some(Token::In));
                        if !negated {
                            return Err(Error::new("expected 'in' after 'not' in marker"));
                        }
                        "in".into()
                    }
                    Some(Token::In) => "in".into(),
                    _ => return Err(Error::new("expected a comparison operator in marker")),
                };
                let value = match self.next().cloned() {
                    Some(Token::Str(value)) => value,
                    Some(Token::Ident(value)) => value,
                    _ => return Err(Error::new("expected a value in marker")),
                };
                let left = marker_value(&variable, self.version)?;
                let result = compare_marker(&left, &operator, &value)?;
                Ok(if negated { !result } else { result })
            }
            _ => Err(Error::new("unexpected token in marker")),
        }
    }
}

fn marker_value(variable: &str, version: &str) -> Result<String> {
    let (major, minor) = version_parts(version).unwrap_or((3, 13));
    Ok(match variable {
        "python_version" => format!("{major}.{minor}"),
        "python_full_version" => version.to_string(),
        "sys_platform" => "win32".into(),
        "platform_system" => "Windows".into(),
        "os_name" => "nt".into(),
        "implementation_name" => "cpython".into(),
        "platform_machine" => "AMD64".into(),
        "extra" => String::new(),
        other => return Err(Error::new(format!("unknown marker variable {other}"))),
    })
}

fn numeric_version(text: &str) -> Option<Vec<u64>> {
    let parts: Vec<&str> = text.split('.').collect();
    if parts.is_empty()
        || parts
            .iter()
            .any(|part| part.is_empty() || !part.chars().all(|c| c.is_ascii_digit()))
    {
        return None;
    }
    parts.into_iter().map(|part| part.parse().ok()).collect()
}

fn compare_marker(left: &str, operator: &str, right: &str) -> Result<bool> {
    if let (Some(a), Some(b)) = (numeric_version(left), numeric_version(right)) {
        let length = a.len().max(b.len());
        let pad = |v: &Vec<u64>| {
            let mut copy = v.clone();
            copy.resize(length, 0);
            copy
        };
        let (a, b) = (pad(&a), pad(&b));
        return Ok(match operator {
            "==" => a == b,
            "!=" => a != b,
            "<" => a < b,
            "<=" => a <= b,
            ">" => a > b,
            ">=" => a >= b,
            "~=" => {
                let needed = b.len().saturating_sub(1).max(1);
                a[..needed.min(a.len())] == b[..needed.min(b.len())] && a >= b
            }
            other => return Err(Error::new(format!("unsupported marker operator {other}"))),
        });
    }
    Ok(match operator {
        "==" => left == right,
        "!=" => left != right,
        "<" => left < right,
        "<=" => left <= right,
        ">" => left > right,
        ">=" => left >= right,
        "in" => right.contains(left),
        other => return Err(Error::new(format!("unsupported marker operator {other}"))),
    })
}

fn marker_applies(marker: &str, version: &str) -> Result<bool> {
    let tokens = tokenize_marker(marker)?;
    let mut parser = MarkerParser {
        tokens: &tokens,
        at: 0,
        version,
    };
    let result = parser.parse_or()?;
    if parser.at != tokens.len() {
        return Err(Error::new(format!("unexpected trailing marker tokens in {marker:?}")));
    }
    Ok(result)
}

fn requirement_name(line: &str) -> Option<(String, Option<String>)> {
    let (requirement, marker) = match line.split_once(';') {
        Some((left, right)) => (left.trim(), Some(right.trim())),
        None => (line.trim(), None),
    };
    let name: String = requirement
        .chars()
        .take_while(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | '.'))
        .collect();
    if name.is_empty() {
        None
    } else {
        Some((normalize_name(&name), marker.map(str::to_string)))
    }
}

fn package_closure(site_packages: &Path, python_version: &str) -> Result<Vec<Distribution>> {
    let available = distributions(site_packages)?;
    let mut seen = BTreeMap::new();
    let mut queue: VecDeque<String> = REQUIRED.iter().map(|name| normalize_name(name)).collect();
    while let Some(name) = queue.pop_front() {
        if seen.contains_key(&name) {
            continue;
        }
        let distribution = available
            .get(&name)
            .ok_or_else(|| Error::new(format!("the skill venv has no {name} distribution")))?;
        for line in distribution.metadata.lines() {
            let Some(requirement) = line.strip_prefix("Requires-Dist:") else {
                continue;
            };
            let Some((dependency, marker)) = requirement_name(requirement) else {
                return Err(Error::new(format!(
                    "cannot parse Requires-Dist {requirement:?} of {}",
                    distribution.name
                )));
            };
            if let Some(marker) = marker
                && !marker_applies(&marker, python_version)?
            {
                continue;
            }
            if !seen.contains_key(&dependency) {
                queue.push_back(dependency);
            }
        }
        seen.insert(name.clone(), distribution.clone());
    }
    let mut values: Vec<Distribution> = seen.into_values().collect();
    values.sort_by(|left, right| left.normalized.cmp(&right.normalized));
    Ok(values)
}

fn csv_first_field(line: &str) -> String {
    if let Some(rest) = line.strip_prefix('"') {
        let mut out = String::new();
        let mut chars = rest.chars().peekable();
        while let Some(c) = chars.next() {
            if c == '"' {
                if chars.peek() == Some(&'"') {
                    chars.next();
                    out.push('"');
                } else {
                    break;
                }
            } else {
                out.push(c);
            }
        }
        out
    } else {
        line.split(',').next().unwrap_or("").to_string()
    }
}

fn record_files(dist: &Distribution) -> Result<Vec<String>> {
    let record = dist.dist_info.join("RECORD");
    let text = fs::read_to_string(&record).context(|| format!("reading {}", record.display()))?;
    let mut files = BTreeSet::new();
    for line in text.lines() {
        let field = csv_first_field(line.trim_end_matches('\r'));
        if field.is_empty() || field.starts_with('/') || field.contains(':') {
            continue;
        }
        let path = Path::new(&field);
        if path.components().any(|part| !matches!(part, Component::Normal(_))) {
            continue;
        }
        files.insert(field);
    }
    let dist_info_name = dist
        .dist_info
        .file_name()
        .map(|name| name.to_string_lossy().into_owned())
        .unwrap_or_default();
    for name in ["METADATA", "RECORD"] {
        let relative = format!("{dist_info_name}/{name}");
        if dist.dist_info.join(name).is_file() {
            files.insert(relative);
        }
    }
    Ok(files.into_iter().collect())
}

fn skip_python_source(relative: &Path) -> bool {
    let parts: Vec<String> = relative
        .components()
        .filter_map(|part| match part {
            Component::Normal(name) => Some(name.to_string_lossy().to_ascii_lowercase()),
            _ => None,
        })
        .collect();
    match parts.first().map(String::as_str) {
        Some("include" | "libs" | "tcl" | "scripts" | "pip.cmd" | "pip3.cmd") => true,
        Some("lib") if parts.get(1).is_some_and(|part| part == "site-packages") => true,
        _ => false,
    }
}

fn copy_packages(
    skill_site_packages: &Path,
    target_site_packages: &Path,
    distributions: &[Distribution],
) -> Result<()> {
    fs::create_dir_all(target_site_packages).context(|| format!("making {}", target_site_packages.display()))?;
    for dist in distributions {
        for relative in record_files(dist)? {
            let source = skill_site_packages.join(Path::new(&relative));
            let target = target_site_packages.join(Path::new(&relative));
            let metadata = match fs::symlink_metadata(&source) {
                Ok(metadata) => metadata,
                Err(error) if error.kind() == io::ErrorKind::NotFound && relative.ends_with(".pyc") => continue,
                Err(error) if error.kind() == io::ErrorKind::NotFound => {
                    return Err(Error::new(format!(
                        "the skill venv is missing {} from {}",
                        relative, dist.name
                    )));
                }
                Err(error) => return Err(error).context(|| format!("reading {}", source.display())),
            };
            if !metadata.is_file() {
                return Err(Error::new(format!(
                    "{} in the skill venv is not a regular file",
                    source.display()
                )));
            }
            if let Some(parent) = target.parent() {
                fs::create_dir_all(parent).context(|| format!("making {}", parent.display()))?;
            }
            winfs::copy_file(&source, &target, false)?;
        }
    }
    Ok(())
}

fn media_dlls(ffmpeg: &Path, ffprobe: &Path) -> Result<Vec<(String, PathBuf)>> {
    let mut found: BTreeMap<String, (String, PathBuf)> = BTreeMap::new();
    for source in [ffmpeg, ffprobe] {
        let folder = source
            .parent()
            .ok_or_else(|| Error::new("media program has no folder"))?;
        let entries = fs::read_dir(folder).context(|| format!("reading {}", folder.display()))?;
        for entry in entries {
            let entry = entry.context(|| format!("reading {}", folder.display()))?;
            let name = entry.file_name().to_string_lossy().into_owned();
            if !name.to_ascii_lowercase().ends_with(".dll") {
                continue;
            }
            let path = winfs::canonical_local(&entry.path())?;
            let info = winfs::info_of(&path)?;
            if !info.is_regular() {
                return Err(Error::new(format!(
                    "the media DLL {} is not a regular file",
                    path.display()
                )));
            }
            let key = name.to_ascii_lowercase();
            match found.get(&key) {
                Some((_, existing)) if existing != &path => {
                    return Err(Error::new(format!(
                        "two media folders hold different DLLs named {name}"
                    )));
                }
                Some(_) => {}
                None => {
                    found.insert(key, (name, path));
                }
            }
        }
    }
    Ok(found.into_values().collect())
}

fn identity_file(role: &str, path: &Path) -> Result<SourceIdentity> {
    let info = winfs::info_of(path)?;
    if !info.is_regular() {
        return Err(Error::new(format!("{} is not a regular file", path.display())));
    }
    let plain = winfs::canonical_local(path)?;
    Ok(SourceIdentity {
        role: role.to_string(),
        path: plain.to_string_lossy().into_owned(),
        size: info.size,
        mtime: info.mtime,
        file_id: info.file_id,
    })
}

fn identity_tree(role: &str, folder: &Path) -> Result<SourceIdentity> {
    let info = winfs::info_of(folder)?;
    if !info.is_dir() {
        return Err(Error::new(format!("{} is not a folder", folder.display())));
    }
    let plain = winfs::canonical_local(folder)?;
    let text = winfs::tree_identity(&plain, false, &|_, relative| skip_python_source(relative))?;
    Ok(SourceIdentity {
        role: role.to_string(),
        path: plain.to_string_lossy().into_owned(),
        size: 0,
        mtime: 0,
        file_id: sha256_hex(text.as_bytes()),
    })
}

fn revision_root(layout: &RuntimeLayout) -> Result<PathBuf> {
    Path::new(&layout.python_base)
        .parent()
        .filter(|parent| !parent.as_os_str().is_empty())
        .map(Path::to_path_buf)
        .ok_or_else(|| Error::new("a runtime layout has no revision folder"))
}

struct BuildGuard {
    root: PathBuf,
    armed: bool,
}

impl Drop for BuildGuard {
    fn drop(&mut self) {
        if self.armed {
            let _ = fs::remove_dir_all(&self.root);
        }
    }
}

fn validate_in_profile(profile: &confinement::Profile, layout: &RuntimeLayout) -> Result<()> {
    let root = revision_root(layout)?;
    let script = "\
import sys, subprocess
import numpy, PIL, scipy, pykakasi
from PIL import Image
from scipy import ndimage
assert '日本語'.encode('utf-8')
for name, path in [('ffmpeg', sys.argv[1]), ('ffprobe', sys.argv[2])]:
    done = subprocess.run([path, '-version'], capture_output=True, text=True)
    assert done.returncode == 0 and name in done.stdout.lower(), (name, done.returncode, done.stdout[:200], done.stderr[:200])
print('ok')
";
    let media = Path::new(&layout.ffmpeg_bin)
        .parent()
        .map(Path::to_path_buf)
        .unwrap_or_else(|| root.clone());
    let command = ConfinedCommand {
        program: PathBuf::from(&layout.venv_python),
        arguments: vec![
            OsString::from("-B"),
            OsString::from("-E"),
            OsString::from("-s"),
            OsString::from("-X"),
            OsString::from("utf8"),
            OsString::from("-c"),
            OsString::from(script),
            OsString::from(&layout.ffmpeg_bin),
            OsString::from(&layout.ffprobe_bin),
        ],
        working_directory: root,
        environment: vec![(OsString::from("PATH"), media.into_os_string())],
    };
    let completed = confinement::run_confined(profile, &command, b"", VALIDATION_TIMEOUT, &|| false)?
        .ok_or_else(|| Error::new("runtime validation was paused"))?;
    if completed.code != 0 {
        return Err(Error::new(format!(
            "runtime validation exited with {}: {}",
            completed.code,
            last_text(&completed.stderr)
        )));
    }
    if !String::from_utf8_lossy(&completed.stdout).contains("ok") {
        return Err(Error::new(format!(
            "runtime validation printed no confirmation: {}",
            last_text(&completed.stdout)
        )));
    }
    Ok(())
}

/// Builds or reuses the runtime copy for `sources` below `support_dir/confined`.
pub fn provision(support_dir: &str, sources: &RuntimeSources) -> Result<RuntimeLayout> {
    let venv_python = PathBuf::from(&sources.skill_venv_python);
    if !winfs::info_of(&venv_python)?.is_regular() {
        return Err(Error::new(format!(
            "the skill's venv python {} is not a regular file",
            venv_python.display()
        )));
    }
    let venv_python = winfs::canonical_local(&venv_python)?;
    let venv_dir = venv_python
        .parent()
        .and_then(Path::parent)
        .ok_or_else(|| Error::new("the skill venv python has no venv folder"))?
        .to_path_buf();
    let config = pyvenv_config(&venv_dir)?;
    let base_dir = match config.get("home").filter(|home| !home.is_empty()) {
        Some(home) => PathBuf::from(home),
        None => config
            .get("executable")
            .and_then(|path| Path::new(path).parent())
            .map(Path::to_path_buf)
            .ok_or_else(|| Error::new("the skill venv's pyvenv.cfg has no home or executable"))?,
    };
    let base_dir = winfs::canonical_local(&base_dir)?;
    let base_python = base_dir.join("python.exe");
    let (base_major, base_minor, base_patch) = python_version(&base_python)?;
    let base_version = format!("{base_major}.{base_minor}.{base_patch}");
    let skill_version = match config.get("version").filter(|version| !version.is_empty()) {
        Some(version) => version.clone(),
        None => {
            let (major, minor, patch) = python_version(&venv_python)?;
            format!("{major}.{minor}.{patch}")
        }
    };
    let (skill_major, skill_minor) = version_parts(&skill_version)
        .ok_or_else(|| Error::new(format!("invalid skill Python version {skill_version:?}")))?;
    let minor_match = (base_major, base_minor) == (skill_major, skill_minor);

    let ffmpeg = winfs::canonical_local(Path::new(&sources.ffmpeg))?;
    let ffprobe = winfs::canonical_local(Path::new(&sources.ffprobe))?;
    for program in [&ffmpeg, &ffprobe] {
        if !winfs::info_of(program)?.is_regular() {
            return Err(Error::new(format!(
                "{} is not a regular media executable",
                program.display()
            )));
        }
    }
    let dlls = media_dlls(&ffmpeg, &ffprobe)?;

    let skill_site_packages = venv_dir.join("Lib").join("site-packages");
    let packages = if minor_match {
        package_closure(&skill_site_packages, &base_version)?
    } else {
        Vec::new()
    };

    let mut identities = vec![
        identity_file("skill-venv-python", &venv_python)?,
        identity_file("skill-venv-config", &venv_dir.join("pyvenv.cfg"))?,
        identity_tree("python-base", &base_dir)?,
        identity_file("ffmpeg", &ffmpeg)?,
        identity_file("ffprobe", &ffprobe)?,
    ];
    for (name, path) in &dlls {
        identities.push(identity_file(&format!("media-dll:{name}"), path)?);
    }
    for dist in &packages {
        identities.push(identity_file(
            &format!("package:{}", dist.normalized),
            &dist.dist_info.join("METADATA"),
        )?);
        identities.push(identity_file(
            &format!("package-record:{}", dist.normalized),
            &dist.dist_info.join("RECORD"),
        )?);
    }
    identities.sort_by(|left, right| left.role.cmp(&right.role).then(left.path.cmp(&right.path)));
    let packages_mode = if minor_match { "copy" } else { "pip" };
    let description = format!(
        "schema={SCHEMA}\nskill_minor={skill_major}.{skill_minor}\nbase_version={base_version}\npackages={packages_mode}\n{}\n{}",
        serde_json::to_string(&identities)?,
        packages
            .iter()
            .map(|dist| format!("{}=={}", dist.name, dist.version))
            .collect::<Vec<_>>()
            .join(",")
    );
    let revision = sha256_hex(description.as_bytes())[..16].to_string();
    let confined = confined_root(support_dir);
    let root = PathBuf::from(join(&confined, &revision));
    let manifest_path = root.join(MANIFEST);

    if manifest_path.is_file() {
        let manifest: RuntimeManifest = serde_json::from_str(&fs::read_to_string(&manifest_path)?)
            .context(|| format!("reading {}", manifest_path.display()))?;
        if manifest.schema == SCHEMA
            && manifest.layout.revision == revision
            && [
                Path::new(&manifest.layout.python_base).join("python.exe"),
                PathBuf::from(&manifest.layout.venv_python),
                PathBuf::from(&manifest.layout.ffmpeg_bin),
                PathBuf::from(&manifest.layout.ffprobe_bin),
            ]
            .iter()
            .all(|path| path.is_file())
        {
            return Ok(manifest.layout);
        }
    }
    fs::create_dir_all(&confined).context(|| format!("making {}", confined))?;
    if fs::symlink_metadata(&root).is_ok() {
        files::discard(&root.to_string_lossy()).context(|| format!("removing incomplete {}", root.display()))?;
    }
    fs::create_dir_all(&root).context(|| format!("making {}", root.display()))?;
    let mut guard = BuildGuard {
        root: root.clone(),
        armed: true,
    };

    let python_dir = root.join("python");
    winfs::copy_tree(&base_dir, &python_dir, false, &|_, relative| {
        skip_python_source(relative)
    })?;
    let media_dir = root.join("media");
    fs::create_dir_all(&media_dir).context(|| format!("making {}", media_dir.display()))?;
    let ffmpeg_bin = media_dir.join("ffmpeg.exe");
    let ffprobe_bin = media_dir.join("ffprobe.exe");
    winfs::copy_file(&ffmpeg, &ffmpeg_bin, false)?;
    winfs::copy_file(&ffprobe, &ffprobe_bin, false)?;
    for (name, path) in &dlls {
        winfs::copy_file(path, &media_dir.join(name), false)?;
    }

    let cache_root = root.join("meeting-report");
    fs::create_dir_all(&cache_root).context(|| format!("making {}", cache_root.display()))?;
    let venv_dir = cache_root.join("venv");
    let copied_python = python_dir.join("python.exe");
    if !winfs::info_of(&copied_python)?.is_regular() {
        return Err(Error::new(format!(
            "the copied Python {} is missing",
            copied_python.display()
        )));
    }
    let venv_dir_text = venv_dir.to_string_lossy().into_owned();
    let mut venv_args = vec!["-m", "venv"];
    if minor_match {
        venv_args.push("--without-pip");
    }
    venv_args.push(&venv_dir_text);
    run_unconfined(&copied_python, &venv_args, BUILD_TIMEOUT, Some(&python_dir))?;
    let venv_python = venv_dir.join("Scripts").join("python.exe");
    if !winfs::info_of(&venv_python)?.is_regular() {
        return Err(Error::new(format!(
            "the confined venv python {} was not created",
            venv_python.display()
        )));
    }
    if minor_match {
        copy_packages(
            &skill_site_packages,
            &venv_dir.join("Lib").join("site-packages"),
            &packages,
        )?;
    } else {
        log::warn(format!(
            "the skill venv is Python {skill_version} but the copied base is {base_version}; installing the confined packages with pip"
        ));
        let venv_python_text = venv_python.to_string_lossy().into_owned();
        run_unconfined(
            &venv_python,
            &[
                "-m",
                "pip",
                "install",
                "--disable-pip-version-check",
                "--no-input",
                "numpy",
                "pillow",
                "scipy",
                "pykakasi",
            ],
            PIP_TIMEOUT,
            Some(&venv_dir),
        )
        .map_err(|error| {
            Error::new(format!(
                "installing confined packages with pip into {venv_python_text} failed: {error}"
            ))
        })?;
    }

    let layout = RuntimeLayout {
        python_base: python_dir.to_string_lossy().into_owned(),
        venv_python: venv_python.to_string_lossy().into_owned(),
        ffmpeg_bin: ffmpeg_bin.to_string_lossy().into_owned(),
        ffprobe_bin: ffprobe_bin.to_string_lossy().into_owned(),
        source_identities: identities,
        revision: revision.clone(),
    };
    validate_layout(&layout)?;
    let manifest = RuntimeManifest {
        schema: SCHEMA,
        runner_version: env!("CARGO_PKG_VERSION").to_string(),
        layout: layout.clone(),
    };
    files::write_atomically(&manifest_path.to_string_lossy(), &(files::to_json(&manifest, 2) + "\n"))?;
    guard.armed = false;
    Ok(layout)
}

/// Loads the last good runtime layout below `support_dir/confined`.
pub fn current_layout(support_dir: &str) -> Result<RuntimeLayout> {
    let confined = confined_root(support_dir);
    let entries = match fs::read_dir(&confined) {
        Ok(entries) => entries,
        Err(error) if error.kind() == io::ErrorKind::NotFound => {
            return Err(Error::new(format!(
                "the confined runtime is missing at {confined}; run setup"
            )));
        }
        Err(error) => return Err(error).context(|| format!("reading {confined}")),
    };
    let mut best: Option<(SystemTime, RuntimeLayout)> = None;
    for entry in entries {
        let entry = entry.context(|| format!("reading {confined}"))?;
        let folder = entry.path();
        if !entry.file_type().is_ok_and(|kind| kind.is_dir()) {
            continue;
        }
        let manifest_path = folder.join(MANIFEST);
        let Ok(text) = fs::read_to_string(&manifest_path) else {
            continue;
        };
        let Ok(manifest) = serde_json::from_str::<RuntimeManifest>(&text) else {
            continue;
        };
        if manifest.schema != SCHEMA
            || entry.file_name().to_string_lossy() != manifest.layout.revision
            || ![
                Path::new(&manifest.layout.python_base).join("python.exe"),
                PathBuf::from(&manifest.layout.venv_python),
                PathBuf::from(&manifest.layout.ffmpeg_bin),
                PathBuf::from(&manifest.layout.ffprobe_bin),
            ]
            .iter()
            .all(|path| path.is_file())
        {
            continue;
        }
        let Ok(modified) = fs::metadata(&manifest_path).and_then(|metadata| metadata.modified()) else {
            continue;
        };
        if best.as_ref().is_none_or(|(best_time, _)| modified > *best_time) {
            best = Some((modified, manifest.layout));
        }
    }
    best.map(|(_, layout)| layout)
        .ok_or_else(|| Error::new(format!("no complete confined runtime exists in {confined}; run setup")))
}

/// Validates a layout in the installation's AppContainer profile, which must already exist.
pub fn validate_layout(layout: &RuntimeLayout) -> Result<()> {
    let root = revision_root(layout)?;
    let root_info = winfs::info_of(&root)?;
    if !root_info.is_dir() {
        return Err(Error::new(format!(
            "the runtime revision {} is not a folder",
            root.display()
        )));
    }
    for path in [
        PathBuf::from(&layout.python_base).join("python.exe"),
        PathBuf::from(&layout.venv_python),
        PathBuf::from(&layout.ffmpeg_bin),
        PathBuf::from(&layout.ffprobe_bin),
    ] {
        if !winfs::info_of(&path)?.is_regular() {
            return Err(Error::new(format!("the runtime file {} is missing", path.display())));
        }
    }
    let name = super::replacements::active_profile_name();
    let profile = confinement::existing_profile(&name)?;
    profile
        .empty_folder()
        .map_err(|error| Error::new(format!("emptying the profile folder before validation failed: {error}")))?;
    let sid = profile.sid().clone();
    let result = (|| -> Result<()> {
        confinement::add_grant(&root, &sid, GrantAccess::ReadExecute)?;
        validate_in_profile(&profile, layout)
    })();
    let revoke = confinement::remove_grant(&root, &sid);
    match (result, revoke) {
        (Err(error), revoke) => {
            let mut message = error.to_string();
            if let Err(revoke) = revoke {
                message.push_str(&format!("; removing the validation grant failed: {revoke}"));
            }
            Err(Error::new(message))
        }
        (Ok(()), Err(error)) => Err(error),
        (Ok(()), Ok(())) => Ok(()),
    }
}

/// Grants the profile SID read and execute access to one runtime revision.
pub fn grant_read(layout: &RuntimeLayout, sid: &ProfileSid) -> Result<()> {
    let root = revision_root(layout)?;
    confinement::add_grant(&root, sid, GrantAccess::ReadExecute)
}

/// Removes the profile SID's access to one runtime revision.
pub fn revoke_read(layout: &RuntimeLayout, sid: &ProfileSid) -> Result<()> {
    let root = revision_root(layout)?;
    confinement::remove_grant(&root, sid)
}
