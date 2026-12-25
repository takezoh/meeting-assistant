//! The runner's configuration and where it keeps its files.

use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::io::Read;
use std::path::{Component, Path, PathBuf};
use std::process::Command;
use std::time::Duration;

use serde::{Deserialize, Deserializer, Serialize};
use serde_json::{Map, Value};

use crate::error::{Context, Error, Result};
use crate::files;
use crate::platform;
use crate::protocol::{Destination, RECORDINGS, RelativePath};
use crate::stages::{ReportFormat, join};

pub fn home() -> String {
    std::env::home_dir()
        .map(|path| path.to_string_lossy().into_owned())
        .unwrap_or_default()
}

pub fn config_path() -> String {
    join(&platform::support_dir(), "config.json")
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Config {
    /// meeting-assistant's recordings folder; discovered from the app when absent.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub recordings: Option<String>,
    /// Absolute executable used only to ask meeting-assistant where it records.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub meeting_assistant: Option<String>,
    /// The user's name on their own tile; their voice is the second audio track.
    pub self_name: String,
    /// ISO local time; recordings that started earlier are left alone.
    pub since: String,
    /// The claude executable.
    pub claude: String,
    /// The meeting-report skill's venv python.
    pub venv_python: String,
    #[serde(default = "default_apps")]
    pub apps: Vec<String>,
    #[serde(default = "default_min_minutes")]
    pub min_minutes: f64,
    #[serde(default = "default_max_attempts")]
    pub max_attempts: u32,
    #[serde(default = "default_recording_threshold_sec")]
    pub recording_threshold_sec: f64,
    #[serde(default = "default_model")]
    pub model: String,
    #[serde(default = "default_max_budget_usd")]
    pub max_budget_usd: f64,
    #[serde(default = "default_stage2_timeout_min")]
    pub stage2_timeout_min: f64,
    #[serde(default = "default_notify")]
    pub notify: bool,
    #[serde(default = "default_generate", skip_serializing_if = "skip_generate")]
    pub generate: bool,
    #[serde(default = "default_state_file")]
    pub state_file: String,
    #[serde(default = "default_lock_file")]
    pub lock_file: String,
    #[serde(default = "default_jobs_dir")]
    pub jobs_dir: String,
    /// Where the runner prepares files before moving them into a job; stage 2 cannot write here.
    #[serde(default = "default_staging_dir")]
    pub staging_dir: String,
    #[serde(default = "default_log_dir")]
    pub log_dir: String,
}

#[derive(Debug, Default, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct ProcessingConfig {
    pub transcribe: StageConfig,
    pub generate: StageConfig,
    pub destination: StageConfig,
    pub files: FilesConfig,
    destinations: BTreeMap<String, String>,
    #[serde(skip)]
    generate_options: GenerateOptions,
    #[serde(skip)]
    destination_options: DestinationOptions,
}

#[derive(Debug, Default, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct StageConfig {
    pub script: Option<String>,
    pub settings: Map<String, Value>,
    pub read: Vec<String>,
}

/// The optional files stage after a report is placed.
#[derive(Debug, Default)]
pub struct FilesConfig {
    pub stage: StageConfig,
    pub network: bool,
    pub allow_delete_recording: bool,
}

impl FilesConfig {
    /// Whether the files stage runs: a replacement script, or settings for the bundled files program.
    pub fn enabled(&self) -> bool {
        self.stage.script.is_some() || !self.stage.settings.is_empty()
    }
}

impl<'de> Deserialize<'de> for FilesConfig {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> std::result::Result<Self, D::Error> {
        use serde::de::Error as _;
        let value = Value::deserialize(deserializer)?;
        let map = value
            .as_object()
            .ok_or_else(|| D::Error::custom("files: expected a table"))?;
        let mut script = None;
        let mut settings = Map::new();
        let mut network = None;
        let mut allow_delete_recording = None;
        for (key, value) in map {
            match key.as_str() {
                "script" => {
                    script = serde_json::from_value::<Option<String>>(value.clone())
                        .map_err(|error| D::Error::custom(format!("files.script: {error}")))?;
                }
                "settings" => {
                    settings = value
                        .as_object()
                        .cloned()
                        .ok_or_else(|| D::Error::custom("files.settings: expected a table"))?;
                }
                "network" => {
                    network = Some(
                        serde_json::from_value::<bool>(value.clone())
                            .map_err(|error| D::Error::custom(format!("files.network: {error}")))?,
                    );
                }
                "allow_delete_recording" => {
                    allow_delete_recording = Some(
                        serde_json::from_value::<bool>(value.clone())
                            .map_err(|error| D::Error::custom(format!("files.allow_delete_recording: {error}")))?,
                    );
                }
                "read" => {
                    return Err(D::Error::custom(
                        "files.read: read grants are only supported on the transcribe stage",
                    ));
                }
                other => {
                    return Err(D::Error::custom(format!("files: unknown key {other:?}")));
                }
            }
        }
        if script.is_none() {
            if network.is_some() {
                return Err(D::Error::custom("files.network: requires files.script"));
            }
            if allow_delete_recording.is_some() && settings.is_empty() {
                return Err(D::Error::custom(
                    "files.allow_delete_recording: requires files.script or files.settings",
                ));
            }
        }
        Ok(FilesConfig {
            stage: StageConfig {
                script,
                settings,
                read: Vec::new(),
            },
            network: network.unwrap_or(false),
            allow_delete_recording: allow_delete_recording.unwrap_or(false),
        })
    }
}

const MAX_USER_FILE: u64 = 1024 * 1024;
const TEMPLATE_PLACEHOLDERS: &[&str] = &[
    "TITLE",
    "SUBTITLE",
    "SPEAKER_CSS",
    "SPEAKER_KEY",
    "MINUTES_BODY",
    "TRANSCRIPT_BODY",
];

#[derive(Debug, Default, Deserialize)]
#[serde(default, deny_unknown_fields)]
struct GenerateSettings {
    instructions: Option<String>,
    format: Option<ReportFormat>,
    template: Option<String>,
}

#[derive(Debug, Clone, Default)]
pub struct GenerateOptions {
    pub format: ReportFormat,
    pub instructions: Option<String>,
    pub template: Option<String>,
}

#[derive(Debug, Clone)]
pub struct DestinationOptions {
    pub destination: String,
    pub path: Option<String>,
    pub copy_recording: bool,
}

impl Default for DestinationOptions {
    fn default() -> Self {
        Self {
            destination: RECORDINGS.into(),
            path: None,
            copy_recording: false,
        }
    }
}

pub(crate) const COHERE_LANGUAGES: &[&str] = &[
    "en", "fr", "de", "it", "es", "pt", "el", "nl", "pl", "zh", "ja", "ko", "vi", "ar",
];
pub(crate) const MULTI_LANGUAGES: &[&str] = &["ja", "en", "zh", "ko"];

#[derive(Debug, Default, Deserialize)]
#[serde(default, deny_unknown_fields)]
struct TranscribeSettings {
    engine: Option<Engine>,
    diarizer: Option<Diarizer>,
    languages: Option<Vec<String>>,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "lowercase")]
enum Engine {
    Cohere,
    Reazon,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "lowercase")]
enum Diarizer {
    Nemotron,
    Pyannote,
}

impl ProcessingConfig {
    pub(crate) fn for_recordings(recordings: &str) -> Self {
        Self {
            destinations: BTreeMap::from([(RECORDINGS.into(), recordings.into())]),
            ..Self::default()
        }
    }

    pub fn load(config_path: &str, config: &Config, skill: &str, recordings: &str) -> Result<Self> {
        let path = absolute_path(Path::new(config_path))?.with_file_name("processing.toml");
        let processing = match fs::symlink_metadata(&path) {
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => Self::default(),
            Err(error) => return Err(error).context(|| format!("reading {}", path.display())),
            Ok(metadata) if metadata.is_file() && metadata.len() <= 1024 * 1024 => {
                let python = Path::new(&config.venv_python);
                if !python.is_absolute() {
                    return Err(Error::new("venv_python must be absolute"));
                }
                let mut command = Command::new(python);
                command
                    .args(platform::PYTHON_FLAGS)
                    .arg(join(&join(skill, "processing"), "load_config.py"))
                    .arg(&path);
                #[cfg(windows)]
                command.env("NoDefaultCurrentDirectoryInExePath", "1");
                let result = platform::run(command, b"", Duration::from_secs(15), &|| false, false)?
                    .expect("the configuration loader does not pause");
                if result.code != 0 {
                    return Err(Error::new(format!(
                        "processing.toml: {}",
                        String::from_utf8_lossy(&result.stderr)
                            .chars()
                            .take(1000)
                            .collect::<String>()
                    )));
                }
                let mut processing: Self =
                    serde_json::from_slice(&result.stdout).context(|| format!("reading {}", path.display()))?;
                let parent = path.parent().expect("configuration file has a parent");
                processing.validate(parent, config, recordings)?;
                processing.resolve_scripts(parent)?;
                processing
            }
            Ok(_) => {
                return Err(Error::new(
                    "processing.toml must be a regular file no larger than 1 MiB",
                ));
            }
        };
        processing.with_recordings(recordings)
    }

    fn validate(&mut self, parent: &Path, config: &Config, recordings: &str) -> Result<()> {
        #[cfg(unix)]
        let _ = recordings;
        if self.files.network && self.files.stage.script.is_none() {
            return Err(Error::new("files.network: requires files.script"));
        }
        if self.files.allow_delete_recording && !self.files.enabled() {
            return Err(Error::new(
                "files.allow_delete_recording: requires files.script or files.settings",
            ));
        }
        for (stage, read) in [
            ("generate", &self.generate.read),
            ("destination", &self.destination.read),
            ("files", &self.files.stage.read),
        ] {
            if !read.is_empty() {
                return Err(Error::new(format!(
                    "{stage}.read: read grants are only supported on the transcribe stage"
                )));
            }
        }
        if !self.transcribe.read.is_empty() {
            if self.transcribe.script.is_none() {
                return Err(Error::new("transcribe.read: read grants require a transcribe script"));
            }
            self.transcribe.read = resolve_read(&self.transcribe.read, parent, config, recordings)?;
        }
        if self.transcribe.script.is_none() {
            parse_transcribe_settings(&self.transcribe.settings)?;
        }
        if self.generate.script.is_none() {
            self.generate_options = parse_generate_settings(parent, &self.generate.settings)?;
        }
        if self.destination.script.is_none() {
            let options = parse_destination_settings(&self.destination.settings)?;
            if options.destination != RECORDINGS && !self.destinations.contains_key(&options.destination) {
                return Err(Error::new(format!(
                    "destination.settings.destination: unknown destination {:?}",
                    options.destination
                )));
            }
            self.destination_options = options;
        }
        if self.files.stage.script.is_none() {
            parse_files_settings(&self.files, &self.destinations)?;
        }
        Ok(())
    }

    /// The first configured replacement script key, such as `transcribe.script`.
    pub fn replacement_key(&self) -> Option<String> {
        for (name, stage) in [
            ("transcribe", &self.transcribe),
            ("generate", &self.generate),
            ("destination", &self.destination),
            ("files", &self.files.stage),
        ] {
            if stage.script.is_some() {
                return Some(format!("{name}.script"));
            }
        }
        None
    }

    /// Whether any stage uses a replacement script.
    pub fn has_replacement(&self) -> bool {
        self.replacement_key().is_some()
    }

    pub(crate) fn generate_options(&self) -> &GenerateOptions {
        &self.generate_options
    }

    pub(crate) fn destination_options(&self) -> &DestinationOptions {
        &self.destination_options
    }

    fn resolve_scripts(&mut self, parent: &Path) -> Result<()> {
        for stage in [
            &mut self.transcribe,
            &mut self.generate,
            &mut self.destination,
            &mut self.files.stage,
        ] {
            if let Some(script) = &mut stage.script {
                if script.is_empty() || script.chars().any(char::is_control) {
                    return Err(Error::new("invalid processing script path"));
                }
                *script = path_text(parent.join(&*script))?;
            }
        }
        Ok(())
    }

    pub(crate) fn with_recordings(mut self, recordings: &str) -> Result<Self> {
        if self.destinations.contains_key(RECORDINGS) {
            return Err(Error::new("recordings is a reserved destination ID"));
        }
        for (id, directory) in &mut self.destinations {
            if id.trim().is_empty()
                || id.chars().any(char::is_control)
                || !Path::new(directory).is_absolute()
                || Path::new(directory)
                    .components()
                    .any(|part| part == std::path::Component::ParentDir)
                || directory.chars().any(char::is_control)
            {
                return Err(Error::new(format!(
                    "invalid destination {id:?}: expected an ID and an absolute directory"
                )));
            }
            // A temporarily unreachable root is classified as waiting when the runner resolves it;
            // only an invalid configured value is a configuration error here.
            if let Ok(resolved) = resolve_root(directory) {
                *directory = resolved;
            }
        }
        self.destinations.insert(RECORDINGS.into(), recordings.into());
        Ok(self)
    }

    pub fn read_grants(&self) -> Result<Vec<platform::ReadGrant>> {
        self.transcribe
            .read
            .iter()
            .map(|path| {
                let path = PathBuf::from(path);
                let metadata =
                    fs::metadata(&path).context(|| format!("reading transcribe read grant {}", path.display()))?;
                if metadata.is_dir() {
                    Ok(platform::ReadGrant::Directory(path))
                } else if metadata.is_file() {
                    Ok(platform::ReadGrant::File(path))
                } else {
                    Err(Error::new(format!(
                        "transcribe.read: {} is not a regular file or directory",
                        path.display()
                    )))
                }
            })
            .collect()
    }

    pub fn destinations(&self) -> Vec<Destination> {
        self.destinations
            .keys()
            .map(|id| Destination {
                id: id.clone(),
                label: if id == RECORDINGS {
                    "Recordings".into()
                } else {
                    id.clone()
                },
            })
            .collect()
    }

    pub fn root(&self, id: &str) -> Result<&str> {
        self.destinations
            .get(id)
            .map(String::as_str)
            .ok_or_else(|| Error::new(format!("unapproved destination {id:?}")))
    }
}

fn parse_transcribe_settings(settings: &Map<String, Value>) -> Result<TranscribeSettings> {
    let parsed = match serde_json::from_value::<TranscribeSettings>(Value::Object(settings.clone())) {
        Ok(parsed) => parsed,
        Err(error) => {
            for key in ["engine", "diarizer", "languages"] {
                let Some(value) = settings.get(key) else { continue };
                let parsed = match key {
                    "engine" => serde_json::from_value::<Engine>(value.clone()).map(|_| ()),
                    "diarizer" => serde_json::from_value::<Diarizer>(value.clone()).map(|_| ()),
                    _ => serde_json::from_value::<Vec<String>>(value.clone()).map(|_| ()),
                };
                if let Err(error) = parsed {
                    return Err(Error::new(format!("transcribe.settings.{key}: {error}")));
                }
            }
            return Err(Error::new(format!("transcribe.settings: {error}")));
        }
    };
    validate_transcribe_settings(&parsed)?;
    Ok(parsed)
}

fn parse_generate_settings(parent: &Path, settings: &Map<String, Value>) -> Result<GenerateOptions> {
    let parsed = match serde_json::from_value::<GenerateSettings>(Value::Object(settings.clone())) {
        Ok(parsed) => parsed,
        Err(error) => {
            for key in ["instructions", "format", "template"] {
                let Some(value) = settings.get(key) else { continue };
                let parsed = match key {
                    "format" => serde_json::from_value::<ReportFormat>(value.clone()).map(|_| ()),
                    _ => serde_json::from_value::<String>(value.clone()).map(|_| ()),
                };
                if let Err(error) = parsed {
                    return Err(Error::new(format!("generate.settings.{key}: {error}")));
                }
            }
            return Err(Error::new(format!("generate.settings: {error}")));
        }
    };
    let format = parsed.format.unwrap_or_default();
    if format == ReportFormat::Markdown && parsed.template.is_some() {
        return Err(Error::new(
            "generate.settings.template: a custom template is not supported with the markdown format; choose html or remove the template",
        ));
    }
    let instructions = parsed
        .instructions
        .as_deref()
        .map(|path| load_user_file(parent, "instructions", path))
        .transpose()?;
    let template = parsed
        .template
        .as_deref()
        .map(|path| load_user_file(parent, "template", path))
        .transpose()?;
    if let Some(template) = &template {
        validate_template(template)?;
    }
    Ok(GenerateOptions {
        format,
        instructions,
        template,
    })
}

#[derive(Debug, Default, Deserialize)]
#[serde(default, deny_unknown_fields)]
struct DestinationSettings {
    destination: Option<String>,
    path: Option<String>,
    copy_recording: Option<bool>,
}

fn parse_destination_settings(settings: &Map<String, Value>) -> Result<DestinationOptions> {
    let parsed = match serde_json::from_value::<DestinationSettings>(Value::Object(settings.clone())) {
        Ok(parsed) => parsed,
        Err(error) => {
            for key in ["destination", "path", "copy_recording"] {
                let Some(value) = settings.get(key) else { continue };
                let valid = match key {
                    "copy_recording" => serde_json::from_value::<bool>(value.clone()).map(|_| ()),
                    _ => serde_json::from_value::<String>(value.clone()).map(|_| ()),
                };
                if let Err(error) = valid {
                    return Err(Error::new(format!("destination.settings.{key}: {error}")));
                }
            }
            return Err(Error::new(format!("destination.settings: {error}")));
        }
    };
    let destination = parsed.destination.unwrap_or_else(|| RECORDINGS.into());
    if destination.trim().is_empty() || destination.chars().any(char::is_control) {
        return Err(Error::new(
            "destination.settings.destination: expected a destination ID",
        ));
    }
    if let Some(path) = &parsed.path {
        validate_destination_pattern(path)
            .map_err(|error| Error::new(format!("destination.settings.path: {error}")))?;
    }
    Ok(DestinationOptions {
        destination,
        path: parsed.path,
        copy_recording: parsed.copy_recording.unwrap_or(false),
    })
}

const FILES_SOURCES: &[&str] = &["report", "transcript", "recording_copy"];

/// Checks the bundled files program's settings when the configuration is read, before any recording.
fn parse_files_settings(files: &FilesConfig, destinations: &BTreeMap<String, String>) -> Result<()> {
    let settings = &files.stage.settings;
    for (key, value) in settings {
        match key.as_str() {
            "place" => {
                let places = value
                    .as_array()
                    .ok_or_else(|| Error::new("files.settings.place: expected a list of tables"))?;
                for (index, place) in places.iter().enumerate() {
                    let at = format!("files.settings.place[{index}]");
                    let place = place
                        .as_object()
                        .ok_or_else(|| Error::new(format!("{at}: expected a table")))?;
                    if let Some(other) = place
                        .keys()
                        .find(|key| !["source", "destination", "path"].contains(&key.as_str()))
                    {
                        return Err(Error::new(format!("{at}: unknown key {other:?}")));
                    }
                    let text = |key: &str| {
                        place
                            .get(key)
                            .and_then(Value::as_str)
                            .ok_or_else(|| Error::new(format!("{at}.{key}: expected a string")))
                    };
                    let source = text("source")?;
                    if !FILES_SOURCES.contains(&source) {
                        return Err(Error::new(format!(
                            "{at}.source: expected one of {}",
                            FILES_SOURCES.join(", ")
                        )));
                    }
                    let destination = text("destination")?;
                    if destination != RECORDINGS && !destinations.contains_key(destination) {
                        return Err(Error::new(format!(
                            "{at}.destination: unknown destination {destination:?}"
                        )));
                    }
                    validate_destination_pattern(text("path")?)
                        .map_err(|error| Error::new(format!("{at}.path: {error}")))?;
                }
            }
            "delete_recording" => {
                let delete = value
                    .as_bool()
                    .ok_or_else(|| Error::new("files.settings.delete_recording: expected a boolean"))?;
                if delete && !files.allow_delete_recording {
                    return Err(Error::new(
                        "files.settings.delete_recording: requires files.allow_delete_recording = true",
                    ));
                }
            }
            other => {
                return Err(Error::new(format!("files.settings: unknown key {other:?}")));
            }
        }
    }
    Ok(())
}

const DESTINATION_TOKENS: &[&str] = &["year", "month", "day", "app", "stem", "suffix"];

pub(crate) struct DestinationTokens<'a> {
    pub year: &'a str,
    pub month: &'a str,
    pub day: &'a str,
    pub app: &'a str,
    pub stem: &'a str,
    pub suffix: &'a str,
}

pub(crate) fn validate_destination_pattern(pattern: &str) -> Result<()> {
    parse_destination_pattern(pattern)?;
    let sample = DestinationTokens {
        year: "2000",
        month: "01",
        day: "01",
        app: "app",
        stem: "stem",
        suffix: ".html",
    };
    expand_destination_pattern(pattern, &sample)?;
    Ok(())
}

pub(crate) fn expand_destination_pattern(pattern: &str, tokens: &DestinationTokens<'_>) -> Result<RelativePath> {
    let path = expand_pattern(pattern, tokens)?;
    validate_destination_path_text(&path)?;
    let path = RelativePath::new(path.clone()).map_err(|error| Error::new(format!("{error}: {path:?}")))?;
    Ok(path)
}

fn expand_pattern(pattern: &str, tokens: &DestinationTokens<'_>) -> Result<String> {
    parse_destination_pattern(pattern)?;
    let mut output = String::with_capacity(pattern.len());
    let mut rest = pattern;
    while let Some(at) = rest.find(['{', '}']) {
        output.push_str(&rest[..at]);
        if rest.as_bytes()[at] == b'}' {
            return Err(Error::new("unexpected } in path pattern"));
        }
        let after = &rest[at + 1..];
        let end = after
            .find('}')
            .ok_or_else(|| Error::new("unclosed placeholder in path pattern"))?;
        let token = &after[..end];
        let value = match token {
            "year" => tokens.year,
            "month" => tokens.month,
            "day" => tokens.day,
            "app" => tokens.app,
            "stem" => tokens.stem,
            "suffix" => tokens.suffix,
            _ => return Err(Error::new(format!("unknown placeholder {{{token}}}"))),
        };
        output.push_str(value);
        rest = &after[end + 1..];
    }
    output.push_str(rest);
    Ok(output)
}

fn parse_destination_pattern(pattern: &str) -> Result<()> {
    if pattern.is_empty() {
        return Err(Error::new("must not be empty"));
    }
    if pattern
        .chars()
        .any(|character| character.is_control() || character == '\\' || character == ':')
    {
        return Err(Error::new(
            "must be a slash-separated relative path without control characters, backslashes or colons",
        ));
    }
    for component in pattern.split('/') {
        if component.is_empty() {
            return Err(Error::new("must not contain an empty path component"));
        }
        if component == "." || component == ".." {
            return Err(Error::new("must not contain a . or .. path component"));
        }
        let mut rest = component;
        while let Some(at) = rest.find(['{', '}']) {
            if rest.as_bytes()[at] == b'}' {
                return Err(Error::new("unexpected } in path pattern"));
            }
            let after = &rest[at + 1..];
            let end = after
                .find('}')
                .ok_or_else(|| Error::new("unclosed placeholder in path pattern"))?;
            let token = &after[..end];
            if token.contains('{') || !DESTINATION_TOKENS.contains(&token) {
                return Err(Error::new(format!("unknown placeholder {{{token}}}")));
            }
            rest = &after[end + 1..];
        }
    }
    Ok(())
}

pub(crate) fn validate_expanded_destination_path(path: &RelativePath) -> Result<()> {
    validate_destination_path_text(path.as_str())
}

fn validate_destination_path_text(path: &str) -> Result<()> {
    if path.len() > 4096 {
        return Err(Error::new("path is longer than 4096 bytes"));
    }
    if path
        .chars()
        .any(|character| character.is_control() || character == '\\' || character == ':')
    {
        return Err(Error::new(format!("expected a safe relative path: {path:?}")));
    }
    for component in path.split('/') {
        validate_destination_component(component)?;
    }
    Ok(())
}

fn validate_destination_component(component: &str) -> Result<()> {
    if component.is_empty() || component == "." || component == ".." {
        return Err(Error::new(format!("invalid path component {component:?}")));
    }
    if component.len() > 255 {
        return Err(Error::new(format!(
            "path component is longer than 255 bytes: {component:?}"
        )));
    }
    if component.to_ascii_lowercase().starts_with(".mmr-") {
        return Err(Error::new(format!(
            "path component {component:?} uses the reserved placement prefix .mmr-"
        )));
    }
    if component.ends_with('.') || component.ends_with(' ') {
        return Err(Error::new(format!(
            "path component {component:?} must not end with a dot or space"
        )));
    }
    if is_windows_device_name(component) {
        return Err(Error::new(format!(
            "path component {component:?} is a reserved Windows device name"
        )));
    }
    Ok(())
}

fn is_windows_device_name(component: &str) -> bool {
    let base = component.split('.').next().unwrap_or(component).to_ascii_uppercase();
    matches!(base.as_str(), "CON" | "PRN" | "AUX" | "NUL")
        || (base.len() == 4
            && (base.starts_with("COM") || base.starts_with("LPT"))
            && base.as_bytes()[3].is_ascii_digit())
}

pub(crate) fn sanitize_destination_component(value: &str) -> String {
    value
        .chars()
        .map(|character| {
            if character.is_control() || matches!(character, '/' | '\\' | ':' | '*' | '?' | '"' | '<' | '>' | '|') {
                '-'
            } else {
                character
            }
        })
        .collect()
}

fn load_user_file(parent: &Path, field: &str, value: &str) -> Result<String> {
    let error = |message: String| Error::new(format!("generate.settings.{field}: {message}"));
    if value.is_empty() || value.chars().any(char::is_control) {
        return Err(error(format!("invalid path {value:?}")));
    }
    let candidate = if Path::new(value).is_absolute() {
        PathBuf::from(value)
    } else {
        parent.join(value)
    };
    let Some(file_name) = candidate.file_name().and_then(|name| name.to_str()) else {
        return Err(error(format!("invalid path {value:?}")));
    };
    let Some(parent_dir) = candidate.parent() else {
        return Err(error(format!("invalid path {value:?}")));
    };
    if file_name.is_empty() || file_name == "." || file_name == ".." || file_name.chars().any(char::is_control) {
        return Err(error(format!("invalid path {value:?}")));
    }
    let parent_text =
        path_text(absolute_path(parent_dir)?).map_err(|_| error(format!("{} must be UTF-8", parent_dir.display())))?;
    let resolved_parent = resolve_root(&parent_text).map_err(|e| error(format!("{value}: {e}")))?;
    let directory =
        platform::Directory::open(Path::new(&resolved_parent)).map_err(|e| error(format!("{value}: {e}")))?;
    let relative = RelativePath::new(file_name).map_err(|e| error(format!("invalid path {value:?}: {e}")))?;
    let file = directory.trusted_input(&relative, MAX_USER_FILE).map_err(|e| {
        error(format!(
            "{value}: must be a nonempty regular UTF-8 file of at most 1 MiB ({e})"
        ))
    })?;
    let mut bytes = Vec::new();
    file.take(MAX_USER_FILE + 1)
        .read_to_end(&mut bytes)
        .map_err(|e| error(format!("{value}: {e}")))?;
    if bytes.is_empty() {
        return Err(error(format!("{value}: must not be empty")));
    }
    if bytes.len() as u64 > MAX_USER_FILE {
        return Err(error(format!("{value}: exceeds the 1 MiB size limit")));
    }
    String::from_utf8(bytes).map_err(|_| error(format!("{value}: must be UTF-8")))
}

fn validate_template(template: &str) -> Result<()> {
    let error = |message: String| Error::new(format!("generate.settings.template: {message}"));
    for name in ["MINUTES_BODY", "TRANSCRIPT_BODY"] {
        let token = format!("{{{{{name}}}}}");
        let count = template.matches(&token).count();
        if count != 1 {
            return Err(error(format!(
                "expected exactly one {token} placeholder, found {count}"
            )));
        }
    }
    let mut rest = template;
    while let Some(start) = rest.find("{{") {
        let after = &rest[start + 2..];
        let Some(end) = after.find("}}") else { break };
        let token = &after[..end];
        let uppercase = token.chars().next().is_some_and(|c| c.is_ascii_uppercase())
            && token
                .chars()
                .all(|c| c.is_ascii_uppercase() || c.is_ascii_digit() || c == '_');
        if uppercase && !TEMPLATE_PLACEHOLDERS.contains(&token) {
            return Err(error(format!("unknown placeholder {{{{{token}}}}}")));
        }
        rest = &after[end + 2..];
    }
    Ok(())
}

fn validate_transcribe_settings(settings: &TranscribeSettings) -> Result<()> {
    match settings.diarizer {
        None | Some(Diarizer::Nemotron) | Some(Diarizer::Pyannote) => {}
    }
    let engine = settings.engine.as_ref().unwrap_or(&Engine::Cohere);
    let Some(languages) = &settings.languages else {
        return Ok(());
    };
    if languages.is_empty() {
        return Err(Error::new("transcribe.settings.languages: must not be empty"));
    }
    let mut seen = BTreeSet::new();
    for language in languages {
        if !seen.insert(language.as_str()) {
            return Err(Error::new(format!(
                "transcribe.settings.languages: duplicate language {language:?}"
            )));
        }
    }
    match engine {
        Engine::Reazon => {
            if !(languages.len() == 1 && languages[0] == "ja") {
                return Err(Error::new(
                    "transcribe.settings.languages: Reazon is Japanese-only; use [\"ja\"] or omit languages",
                ));
            }
        }
        Engine::Cohere => {
            if languages.len() == 1 {
                let code = &languages[0];
                if !COHERE_LANGUAGES.contains(&code.as_str()) {
                    return Err(Error::new(format!(
                        "transcribe.settings.languages: Cohere does not support language {code:?}; expected one of {}",
                        COHERE_LANGUAGES.join(", ")
                    )));
                }
            } else {
                for code in languages {
                    if !MULTI_LANGUAGES.contains(&code.as_str()) {
                        return Err(Error::new(format!(
                            "transcribe.settings.languages: multiple languages must use {}; got {code:?}",
                            MULTI_LANGUAGES.join(", ")
                        )));
                    }
                }
            }
        }
    }
    Ok(())
}

#[cfg(unix)]
fn resolve_read(entries: &[String], parent: &Path, config: &Config, _recordings: &str) -> Result<Vec<String>> {
    let jobs = Path::new(&config.jobs_dir);
    let mut resolved = Vec::with_capacity(entries.len());
    for entry in entries {
        if entry.is_empty() || entry.chars().any(char::is_control) {
            return Err(Error::new(format!("transcribe.read: invalid path {entry:?}")));
        }
        let candidate = if Path::new(entry).is_absolute() {
            PathBuf::from(entry)
        } else {
            parent.join(entry)
        };
        let canonical =
            fs::canonicalize(&candidate).map_err(|error| Error::new(format!("transcribe.read: {entry}: {error}")))?;
        let text = path_text(canonical.clone())
            .map_err(|_| Error::new(format!("transcribe.read: {} must be UTF-8", candidate.display())))?;
        if text.chars().any(char::is_control) {
            return Err(Error::new("transcribe.read: path must not contain control characters"));
        }
        let metadata =
            fs::metadata(&canonical).map_err(|error| Error::new(format!("transcribe.read: {text}: {error}")))?;
        if !metadata.is_file() && !metadata.is_dir() {
            return Err(Error::new(format!(
                "transcribe.read: {text} must be a regular file or directory"
            )));
        }
        if crate::platform::unix::unsafe_read_root(&canonical) {
            return Err(Error::new(format!(
                "transcribe.read: {text} overlaps a system or device root"
            )));
        }
        if crate::platform::unix::read_grants_overlap(&canonical, jobs) {
            return Err(Error::new(format!(
                "transcribe.read: {text} overlaps the writable processing output"
            )));
        }
        resolved.push(text);
    }
    Ok(resolved)
}

#[cfg(windows)]
fn path_components_lower(path: &Path) -> Vec<String> {
    path.components()
        .map(|part| {
            part.as_os_str()
                .to_string_lossy()
                .replace('/', "\\")
                .to_ascii_lowercase()
        })
        .collect()
}

#[cfg(windows)]
fn paths_overlap(left: &Path, right: &Path) -> bool {
    let left = path_components_lower(left);
    let right = path_components_lower(right);
    (left.len() <= right.len() && right[..left.len()] == left)
        || (right.len() <= left.len() && left[..right.len()] == right)
}

#[cfg(windows)]
fn resolved_root(root: &str) -> PathBuf {
    resolve_root(root)
        .map(PathBuf::from)
        .unwrap_or_else(|_| PathBuf::from(root))
}

#[cfg(windows)]
fn resolve_read(entries: &[String], parent: &Path, config: &Config, recordings: &str) -> Result<Vec<String>> {
    use crate::platform::windows::winfs;
    let roots = [
        ("recordings", recordings.to_string()),
        ("writable runner state", config.jobs_dir.clone()),
        ("writable runner state", config.staging_dir.clone()),
        ("writable runner state", config.log_dir.clone()),
        ("writable runner state", platform::support_dir()),
        ("writable runner state", config.state_file.clone()),
        ("writable runner state", config.lock_file.clone()),
    ];
    let roots: Vec<(&str, PathBuf)> = roots
        .into_iter()
        .map(|(name, root)| (name, resolved_root(&root)))
        .collect();
    let mut resolved = Vec::with_capacity(entries.len());
    for entry in entries {
        if entry.is_empty() || entry.chars().any(char::is_control) {
            return Err(Error::new(format!("transcribe.read: invalid path {entry:?}")));
        }
        let candidate = if Path::new(entry).is_absolute() {
            PathBuf::from(entry)
        } else {
            parent.join(entry)
        };
        if !winfs::is_local_drive_path(&candidate) {
            return Err(Error::new(format!(
                "transcribe.read: {entry}: not a local absolute drive path"
            )));
        }
        let info =
            winfs::info_of(&candidate).map_err(|error| Error::new(format!("transcribe.read: {entry}: {error}")))?;
        if info.is_reparse() {
            return Err(Error::new(format!(
                "transcribe.read: {entry} is a link or reparse point"
            )));
        }
        if !info.is_regular() && !info.is_dir() {
            return Err(Error::new(format!(
                "transcribe.read: {entry} must be a regular file or directory"
            )));
        }
        if info.is_regular() && info.links != 1 {
            return Err(Error::new(format!("transcribe.read: {entry} is a hard link")));
        }
        let canonical = winfs::canonical_local(&candidate)
            .map_err(|error| Error::new(format!("transcribe.read: {entry}: {error}")))?;
        let text = path_text(canonical.clone())
            .map_err(|_| Error::new(format!("transcribe.read: {} must be UTF-8", candidate.display())))?;
        if text.chars().any(char::is_control) {
            return Err(Error::new("transcribe.read: path must not contain control characters"));
        }
        for (name, root) in &roots {
            if paths_overlap(&canonical, root) {
                return Err(Error::new(format!(
                    "transcribe.read: {text} overlaps the recordings folder or {name}"
                )));
            }
        }
        resolved.push(text);
    }
    Ok(resolved)
}

pub(crate) fn absolute_path(path: &Path) -> Result<PathBuf> {
    Ok(if path.is_absolute() {
        path.to_path_buf()
    } else {
        std::env::current_dir()?.join(path)
    })
}

/// Resolve user-selected aliases before opening generated paths without following links.
/// A root that does not exist yet keeps its missing components below the resolved parent.
pub(crate) fn resolve_root(path: &str) -> Result<String> {
    fn resolve(path: &Path) -> std::io::Result<PathBuf> {
        match fs::canonicalize(path) {
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                match fs::symlink_metadata(path) {
                    Err(missing) if missing.kind() == std::io::ErrorKind::NotFound => {}
                    _ => return Err(error),
                }
                let (Some(parent), Some(name)) = (path.parent(), path.file_name()) else {
                    return Err(error);
                };
                Ok(resolve(parent)?.join(name))
            }
            result => result,
        }
    }
    let path = absolute_path(Path::new(path))?;
    let resolved = resolve(&path).context(|| format!("resolving configured root {}", path.display()))?;
    path_text(platform::plain_path(resolved)?)
}

pub(crate) fn path_text(path: PathBuf) -> Result<String> {
    path.into_os_string()
        .into_string()
        .map_err(|_| Error::new("processing paths must be UTF-8"))
}

const SHOW_PATHS_TIMEOUT: Duration = Duration::from_secs(5);
const SHOW_PATHS_LIMIT: usize = 256 * 1024;

/// The resolved absolute recordings folder, asking meeting-assistant when the settings do not name one.
pub fn resolve_recordings(config: &Config) -> Result<String> {
    if let Some(recordings) = &config.recordings {
        let resolved = resolve_root(recordings).context(|| "resolving the recordings folder".into())?;
        check_recordings_folder(&resolved)?;
        return Ok(resolved);
    }
    let program = discovery_program(config)?;
    let reported = query_show_paths(&program)?;
    let resolved = resolve_root(&reported).map_err(|error| {
        Error::new(format!(
            "meeting-assistant reported the recordings folder {reported}, which cannot be resolved: {error}"
        ))
    })?;
    check_recordings_folder(&resolved)?;
    Ok(resolved)
}

fn check_recordings_folder(path: &str) -> Result<()> {
    match fs::metadata(path) {
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(()),
        Err(error) => Err(Error::new(format!("reading the recordings folder {path}: {error}"))),
        Ok(metadata) if !metadata.is_dir() => {
            Err(Error::new(format!("the recordings folder {path} is not a directory")))
        }
        Ok(_) => fs::read_dir(path)
            .map(|_| ())
            .map_err(|error| Error::new(format!("reading the recordings folder {path}: {error}"))),
    }
}

pub(crate) const RECORDER_HINT: &str =
    "set \"recordings\" in the settings, or \"meeting_assistant\" for a recorder elsewhere";

fn discovery_program(config: &Config) -> Result<String> {
    if let Some(program) = &config.meeting_assistant {
        let path = Path::new(program);
        if program.is_empty() || program.chars().any(char::is_control) || !path.is_absolute() {
            return Err(Error::new(format!(
                "meeting_assistant must be an absolute executable path: {program:?}"
            )));
        }
        check_executable(program, "meeting_assistant")?;
        return Ok(program.clone());
    }
    let Some(program) = platform::installed_meeting_assistant() else {
        return Err(Error::new(format!("meeting-assistant was not found; {RECORDER_HINT}")));
    };
    check_installed_recorder(&program)?;
    Ok(program)
}

fn check_installed_recorder(program: &str) -> Result<()> {
    check_executable(program, "meeting-assistant").map_err(|error| Error::new(format!("{error}; {RECORDER_HINT}")))
}

fn check_executable(program: &str, what: &str) -> Result<()> {
    let metadata = fs::metadata(program).map_err(|error| Error::new(format!("{what} {program}: {error}")))?;
    if !metadata.is_file() {
        return Err(Error::new(format!("{what} {program} is not a regular file")));
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        if metadata.permissions().mode() & 0o111 == 0 {
            return Err(Error::new(format!("{what} {program} is not executable")));
        }
    }
    Ok(())
}

fn show_paths_command(program: &str) -> Command {
    let mut command = platform::setup_command(program);
    command.arg("--show-paths");
    command
}

fn query_show_paths(program: &str) -> Result<String> {
    let command = show_paths_command(program);
    let done = platform::run(command, b"", SHOW_PATHS_TIMEOUT, &|| false, false)
        .map_err(|error| Error::new(format!("asking meeting-assistant for its recordings folder: {error}")))?
        .expect("the paths query does not pause");
    if done.code != 0 {
        let detail: String = String::from_utf8_lossy(&done.stderr)
            .trim()
            .replace(['\r', '\n'], " ")
            .chars()
            .take(300)
            .collect();
        let suffix = if detail.is_empty() {
            String::new()
        } else {
            format!(": {detail}")
        };
        return Err(Error::new(format!(
            "meeting-assistant --show-paths exited with {}{suffix}",
            done.code
        )));
    }
    parse_show_paths(&done.stdout)
}

fn parse_show_paths(stdout: &[u8]) -> Result<String> {
    if stdout.len() > SHOW_PATHS_LIMIT {
        return Err(Error::new("meeting-assistant --show-paths printed more than 256 KiB"));
    }
    let text = std::str::from_utf8(stdout)
        .map_err(|_| Error::new("meeting-assistant --show-paths printed output that is not UTF-8"))?;
    let line = text
        .strip_suffix("\r\n")
        .or_else(|| text.strip_suffix('\n'))
        .ok_or_else(|| Error::new("meeting-assistant --show-paths did not print one line"))?;
    if line.contains(['\n', '\r']) {
        return Err(Error::new("meeting-assistant --show-paths printed more than one line"));
    }
    #[derive(Deserialize)]
    #[serde(deny_unknown_fields)]
    struct ShowPaths {
        version: u32,
        recordings: String,
    }
    let report: ShowPaths = serde_json::from_str(line).map_err(|error| {
        Error::new(format!(
            "meeting-assistant --show-paths printed an invalid reply: {error}"
        ))
    })?;
    if report.version != 1 {
        return Err(Error::new(format!(
            "meeting-assistant --show-paths reported unsupported version {}",
            report.version
        )));
    }
    validate_reported_recordings(&report.recordings)?;
    Ok(report.recordings)
}

fn validate_reported_recordings(recordings: &str) -> Result<()> {
    let path = Path::new(recordings);
    if recordings.is_empty() || recordings.chars().any(char::is_control) || !path.is_absolute() {
        return Err(Error::new(format!(
            "meeting-assistant reported an invalid recordings folder: {recordings:?}"
        )));
    }
    if path.components().any(|component| component == Component::ParentDir) {
        return Err(Error::new(format!(
            "meeting-assistant reported a recordings folder with a parent component: {recordings}"
        )));
    }
    Ok(())
}

fn default_apps() -> Vec<String> {
    vec!["GoogleMeet".into(), "ZoomWeb".into()]
}
fn default_min_minutes() -> f64 {
    5.0
}
fn default_max_attempts() -> u32 {
    3
}
fn default_recording_threshold_sec() -> f64 {
    60.0
}
fn default_model() -> String {
    "opus".into()
}
fn default_max_budget_usd() -> f64 {
    10.0
}
fn default_stage2_timeout_min() -> f64 {
    90.0
}
fn default_notify() -> bool {
    true
}
fn default_generate() -> bool {
    !cfg!(windows)
}
fn skip_generate(value: &bool) -> bool {
    #[cfg(windows)]
    {
        let _ = value;
        false
    }
    #[cfg(not(windows))]
    {
        *value
    }
}
fn default_state_file() -> String {
    join(&platform::support_dir(), "state.json")
}
fn default_lock_file() -> String {
    join(&platform::support_dir(), "runner.lock")
}
fn default_jobs_dir() -> String {
    platform::jobs_dir()
}
fn default_staging_dir() -> String {
    platform::staging_dir()
}
fn default_log_dir() -> String {
    platform::log_dir()
}

impl Config {
    pub fn new(
        recordings: Option<String>,
        self_name: String,
        since: String,
        claude: String,
        venv_python: String,
    ) -> Config {
        Config {
            recordings,
            meeting_assistant: None,
            self_name,
            since,
            claude,
            venv_python,
            apps: default_apps(),
            min_minutes: default_min_minutes(),
            max_attempts: default_max_attempts(),
            recording_threshold_sec: default_recording_threshold_sec(),
            model: default_model(),
            max_budget_usd: default_max_budget_usd(),
            stage2_timeout_min: default_stage2_timeout_min(),
            notify: default_notify(),
            generate: default_generate(),
            state_file: default_state_file(),
            lock_file: default_lock_file(),
            jobs_dir: default_jobs_dir(),
            staging_dir: default_staging_dir(),
            log_dir: default_log_dir(),
        }
    }

    /// Reads a settings file, refusing a setting it does not know, so that a misspelt one is not ignored.
    pub fn load(path: &str) -> Result<Config> {
        let text = fs::read_to_string(path).context(|| format!("reading {path}"))?;
        Self::parse(&text).context(|| path.to_string())
    }

    pub fn parse(text: &str) -> Result<Config> {
        Ok(serde_json::from_str(text)?)
    }

    pub fn save(&self, path: &str) -> Result<()> {
        files::write_atomically(path, &(files::to_json(self, 2) + "\n"))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const REQUIRED: &str = r#""recordings": "/rec", "self_name": "A", "since": "2026-11-29T20:54:50",
        "claude": "/bin/claude", "venv_python": "/venv/bin/python""#;

    #[test]
    fn missing_settings_take_their_defaults() {
        let config = Config::parse(&format!("{{{REQUIRED}, \"model\": \"sonnet\"}}")).unwrap();
        assert_eq!(config.model, "sonnet");
        assert_eq!(config.apps, ["GoogleMeet", "ZoomWeb"]);
        assert_eq!(
            (config.min_minutes, config.max_attempts, config.max_budget_usd),
            (5.0, 3, 10.0)
        );
        #[cfg(unix)]
        assert!(config.generate);
        #[cfg(windows)]
        assert!(!config.generate);
        #[cfg(unix)]
        assert!(
            Path::new(&config.staging_dir).ends_with(
                Path::new("Library")
                    .join("Caches")
                    .join("MeetingMinutesRunner")
                    .join("staging")
            )
        );
        #[cfg(windows)]
        {
            assert_eq!(Path::new(&config.staging_dir), Path::new(&platform::staging_dir()));
            assert!(Path::new(&config.staging_dir).ends_with(Path::new("staging")));
        }
    }

    #[test]
    fn the_default_settings_are_saved_without_a_generate_key() {
        let config = Config::new(
            Some("/rec".into()),
            "A".into(),
            "2026-11-29".into(),
            "/c".into(),
            "/p".into(),
        );
        let folder = std::env::temp_dir().join(files::unique_name("mmr-config-test-"));
        let path = folder.join("config.json");
        config.save(&path.to_string_lossy()).unwrap();
        let text = fs::read_to_string(&path).unwrap();
        #[cfg(unix)]
        assert!(!text.contains("\"generate\""), "{text}");
        #[cfg(windows)]
        assert!(text.contains("\"generate\": false"), "{text}");
        assert_eq!(Config::parse(&text).unwrap(), config);
        fs::remove_dir_all(folder).unwrap();
    }

    #[test]
    fn omitted_recordings_and_meeting_assistant_are_absent_when_saved() {
        let text = r#"{"self_name":"A","since":"2026-11-29T20:54:50","claude":"/bin/claude","venv_python":"/venv/bin/python"}"#;
        let config = Config::parse(text).unwrap();
        assert!(config.recordings.is_none());
        assert!(config.meeting_assistant.is_none());
        let saved = files::to_json(&config, 2);
        assert!(!saved.contains("\"recordings\""), "{saved}");
        assert!(!saved.contains("\"meeting_assistant\""), "{saved}");
        assert_eq!(Config::parse(&saved).unwrap(), config);

        let mut with_override = config.clone();
        with_override.meeting_assistant = Some("/opt/meeting-assistant".into());
        let saved = files::to_json(&with_override, 2);
        assert!(
            saved.contains("\"meeting_assistant\": \"/opt/meeting-assistant\""),
            "{saved}"
        );
        assert_eq!(Config::parse(&saved).unwrap(), with_override);
    }

    #[test]
    fn settings_from_460dbd6_are_still_read() {
        let config = Config::parse(&format!("{{{REQUIRED}}}")).unwrap();
        assert_eq!(config.recordings.as_deref(), Some("/rec"));
        assert!(config.meeting_assistant.is_none());
        let saved = files::to_json(&config, 2);
        assert!(saved.contains("\"recordings\": \"/rec\""), "{saved}");
        assert_eq!(Config::parse(&saved).unwrap(), config);
    }

    #[test]
    fn generate_false_round_trips() {
        let off = Config::parse(&format!("{{{REQUIRED}, \"generate\": false}}")).unwrap();
        assert!(!off.generate);
        let text = files::to_json(&off, 2);
        assert!(text.contains("\"generate\": false"), "{text}");
        assert_eq!(Config::parse(&text).unwrap(), off);
    }

    #[test]
    fn an_unknown_setting_is_refused() {
        let error = Config::parse(&format!("{{{REQUIRED}, \"max_budget\": 5}}")).unwrap_err();
        assert!(error.to_string().contains("max_budget"), "{error}");
    }

    #[test]
    fn the_settings_round_trip() {
        let config = Config::new(
            Some("/rec".into()),
            "山田".into(),
            "2026-11-29".into(),
            "/c".into(),
            "/p".into(),
        );
        let text = files::to_json(&config, 2);
        assert!(text.contains("山田"));
        assert_eq!(Config::parse(&text).unwrap(), config);
    }

    fn transcribe_settings(value: Value) -> Result<TranscribeSettings> {
        parse_transcribe_settings(value.as_object().expect("settings object"))
    }

    fn assert_refused(value: Value, parts: &[&str]) {
        let error = transcribe_settings(value).unwrap_err().to_string();
        for part in parts {
            assert!(error.contains(part), "{error} is missing {part}");
        }
    }

    #[test]
    fn transcribe_settings_accept_engines_diarizers_and_valid_languages() {
        for value in [
            serde_json::json!({}),
            serde_json::json!({"engine": "cohere"}),
            serde_json::json!({"engine": "reazon"}),
            serde_json::json!({"diarizer": "nemotron"}),
            serde_json::json!({"diarizer": "pyannote"}),
            serde_json::json!({"languages": ["fr"]}),
            serde_json::json!({"languages": ["ja", "en", "zh", "ko"]}),
            serde_json::json!({"engine": "reazon", "languages": ["ja"]}),
            serde_json::json!({"engine": "cohere", "diarizer": "pyannote", "languages": ["ko"]}),
        ] {
            transcribe_settings(value).unwrap();
        }
    }

    #[test]
    fn transcribe_settings_refuse_unknown_keys_and_invalid_values_with_stage_and_key() {
        assert_refused(serde_json::json!({"tempo": "fast"}), &["transcribe", "tempo"]);
        assert_refused(serde_json::json!({"engine": "whisper"}), &["transcribe", "engine"]);
        assert_refused(serde_json::json!({"diarizer": "deep"}), &["transcribe", "diarizer"]);
        for value in [
            serde_json::json!({"languages": []}),
            serde_json::json!({"languages": ["ja", "ja"]}),
            serde_json::json!({"languages": ["JA"]}),
            serde_json::json!({"languages": ["xx"]}),
            serde_json::json!({"languages": ["ja", "fr"]}),
            serde_json::json!({"engine": "reazon", "languages": ["en"]}),
            serde_json::json!({"engine": "reazon", "languages": ["ja", "en"]}),
        ] {
            assert_refused(value, &["transcribe", "languages"]);
        }
    }

    #[test]
    fn read_grants_are_only_for_transcribe() {
        let config = Config::new(
            Some("/rec".into()),
            "A".into(),
            "2026-11-29".into(),
            "/c".into(),
            "/p".into(),
        );
        for stage in ["generate", "destination"] {
            let mut processing = ProcessingConfig::default();
            if stage == "generate" {
                processing.generate.read = vec!["/path".into()];
            } else {
                processing.destination.read = vec!["/path".into()];
            }
            let error = processing
                .validate(Path::new("/config"), &config, "")
                .unwrap_err()
                .to_string();
            assert!(error.contains(stage), "{error}");
            assert!(error.contains("read"), "{error}");
        }
    }

    #[test]
    fn files_config_keeps_raw_settings_and_defaults_both_permissions_off() {
        let processing: ProcessingConfig = serde_json::from_value(serde_json::json!({
            "files": {
                "script": "./after.py",
                "settings": {"archive_folder": "team", "retry": true}
            }
        }))
        .unwrap();
        assert_eq!(processing.files.stage.script.as_deref(), Some("./after.py"));
        assert_eq!(processing.files.stage.settings["archive_folder"], "team");
        assert_eq!(processing.files.stage.settings["retry"], true);
        assert!(processing.files.stage.read.is_empty());
        assert!(!processing.files.network);
        assert!(!processing.files.allow_delete_recording);
        assert_eq!(processing.replacement_key().as_deref(), Some("files.script"));

        let enabled: ProcessingConfig = serde_json::from_value(serde_json::json!({
            "files": {"script": "./after.py", "network": true, "allow_delete_recording": true}
        }))
        .unwrap();
        assert!(enabled.files.network);
        assert!(enabled.files.allow_delete_recording);
    }

    #[test]
    fn files_config_names_unknown_keys_and_rejects_flags_without_script() {
        let error = serde_json::from_value::<ProcessingConfig>(serde_json::json!({
            "files": {"script": "./after.py", "tone": "brief"}
        }))
        .unwrap_err()
        .to_string();
        assert!(error.contains("files") && error.contains("tone"), "{error}");

        let error = serde_json::from_value::<ProcessingConfig>(serde_json::json!({
            "files": {"script": "./after.py", "read": ["/tmp"]}
        }))
        .unwrap_err()
        .to_string();
        assert!(error.contains("files") && error.contains("read"), "{error}");

        for (key, value) in [
            ("network", false),
            ("network", true),
            ("allow_delete_recording", false),
            ("allow_delete_recording", true),
        ] {
            let value = serde_json::json!({"files": {key: value}});
            let error = serde_json::from_value::<ProcessingConfig>(value)
                .unwrap_err()
                .to_string();
            assert!(error.contains("files") && error.contains(key), "{error}");
        }
    }

    fn files_config(value: Value) -> Result<ProcessingConfig> {
        let mut processing: ProcessingConfig =
            serde_json::from_value(value).map_err(|error| Error::new(error.to_string()))?;
        let config = Config::new(
            Some("/rec".into()),
            "A".into(),
            "2026-11-29".into(),
            "/c".into(),
            "/p".into(),
        );
        processing.validate(Path::new("/"), &config, "/rec")?;
        Ok(processing)
    }

    #[test]
    fn bundled_files_settings_turn_the_stage_on_and_are_checked_when_read() {
        assert!(!files_config(serde_json::json!({})).unwrap().files.enabled());
        let processing = files_config(serde_json::json!({
            "destinations": {"archive": "/archive"},
            "files": {
                "allow_delete_recording": true,
                "settings": {
                    "place": [
                        {"source": "transcript", "destination": "archive", "path": "{year}/{stem}.transcript{suffix}"},
                        {"source": "report", "destination": "recordings", "path": "{stem}.copy{suffix}"}
                    ],
                    "delete_recording": true
                }
            }
        }))
        .unwrap();
        assert!(processing.files.enabled());
        assert!(processing.files.stage.script.is_none());
        assert!(processing.files.allow_delete_recording);
        assert_eq!(processing.replacement_key(), None);

        for (settings, allow, expected) in [
            (serde_json::json!({"tone": "brief"}), false, "tone"),
            (serde_json::json!({"place": {"source": "report"}}), false, "list"),
            (
                serde_json::json!({"place": [{"source": "audio", "destination": "archive", "path": "x"}]}),
                false,
                "source",
            ),
            (
                serde_json::json!({"place": [{"source": "report", "destination": "missing", "path": "x"}]}),
                false,
                "missing",
            ),
            (
                serde_json::json!({"place": [{"source": "report", "destination": "archive", "path": "../x"}]}),
                false,
                "..",
            ),
            (
                serde_json::json!({"place": [{"source": "report", "destination": "archive", "path": "{bogus}"}]}),
                false,
                "bogus",
            ),
            (
                serde_json::json!({"place": [{"source": "report", "destination": "archive"}]}),
                false,
                "path",
            ),
            (
                serde_json::json!({"place": [{"source": "report", "destination": "archive", "path": "x", "mode": 1}]}),
                false,
                "mode",
            ),
            (serde_json::json!({"delete_recording": "yes"}), true, "boolean"),
            (
                serde_json::json!({"delete_recording": true}),
                false,
                "allow_delete_recording",
            ),
        ] {
            let mut files = serde_json::json!({"settings": settings});
            if allow {
                files["allow_delete_recording"] = serde_json::json!(true);
            }
            let error = files_config(serde_json::json!({"destinations": {"archive": "/archive"}, "files": files}))
                .unwrap_err()
                .to_string();
            assert!(
                error.contains("files.settings") && error.contains(expected),
                "{expected}: {error}"
            );
        }
        let error = files_config(serde_json::json!({"files": {"settings": {"place": []}, "network": true}}))
            .unwrap_err()
            .to_string();
        assert!(error.contains("files.network"), "{error}");
    }

    fn temp_dir(prefix: &str) -> PathBuf {
        let path = std::env::temp_dir().join(files::unique_name(prefix));
        fs::create_dir_all(&path).unwrap();
        path
    }

    fn generate_config(parent: &Path, settings: Value) -> Result<GenerateOptions> {
        let mut processing = ProcessingConfig::default();
        processing.generate.settings = settings.as_object().expect("settings object").clone();
        let config = Config::new(
            Some("/rec".into()),
            "A".into(),
            "2026-11-29".into(),
            "/c".into(),
            "/p".into(),
        );
        processing.validate(parent, &config, &config.recordings.clone().unwrap_or_default())?;
        Ok(processing.generate_options().clone())
    }

    #[test]
    fn generate_settings_default_to_html_without_user_files() {
        let root = temp_dir("mmr-generate-default-");
        let options = generate_config(&root, serde_json::json!({})).unwrap();
        assert_eq!(options.format, ReportFormat::Html);
        assert!(options.instructions.is_none());
        assert!(options.template.is_none());
        let options = generate_config(&root, serde_json::json!({"format": "markdown"})).unwrap();
        assert_eq!(options.format, ReportFormat::Markdown);
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn generate_settings_load_relative_and_absolute_user_files_once() {
        let root = temp_dir("mmr-generate-files-");
        let template = "<!doctype html><title>{{TITLE}}{{SUBTITLE}}</title>{{SPEAKER_CSS}}{{SPEAKER_KEY}}{{MINUTES_BODY}}{{TRANSCRIPT_BODY}}\n";
        fs::write(root.join("instructions.md"), "Write three sections.\n").unwrap();
        fs::write(root.join("custom.html"), template).unwrap();
        let options = generate_config(
            &root,
            serde_json::json!({"instructions": "instructions.md", "template": "custom.html"}),
        )
        .unwrap();
        assert_eq!(options.format, ReportFormat::Html);
        assert_eq!(options.instructions.as_deref(), Some("Write three sections.\n"));
        assert_eq!(options.template.as_deref(), Some(template));
        let absolute = root.join("instructions.md");
        let options = generate_config(&root, serde_json::json!({"instructions": absolute.to_string_lossy()})).unwrap();
        assert_eq!(options.instructions.as_deref(), Some("Write three sections.\n"));
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn generate_settings_refuse_unknown_keys_and_invalid_formats_with_stage_and_key() {
        let root = temp_dir("mmr-generate-invalid-");
        let error = generate_config(&root, serde_json::json!({"tone": "brief"}))
            .unwrap_err()
            .to_string();
        assert!(error.contains("generate") && error.contains("tone"), "{error}");
        let error = generate_config(&root, serde_json::json!({"format": "pdf"}))
            .unwrap_err()
            .to_string();
        assert!(error.contains("generate") && error.contains("format"), "{error}");
        assert!(error.contains("pdf"), "{error}");
        let error = generate_config(&root, serde_json::json!({"instructions": 42}))
            .unwrap_err()
            .to_string();
        assert!(error.contains("generate") && error.contains("instructions"), "{error}");
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn generate_settings_refuse_markdown_with_a_template() {
        let root = temp_dir("mmr-generate-markdown-template-");
        fs::write(root.join("template.html"), "{{MINUTES_BODY}}{{TRANSCRIPT_BODY}}").unwrap();
        let error = generate_config(
            &root,
            serde_json::json!({"format": "markdown", "template": "template.html"}),
        )
        .unwrap_err()
        .to_string();
        assert!(error.contains("generate.settings.template"), "{error}");
        assert!(error.contains("markdown") && error.contains("html"), "{error}");
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn generate_settings_refuse_unusable_user_files() {
        let root = temp_dir("mmr-generate-unusable-");
        fs::write(root.join("empty.md"), b"").unwrap();
        fs::write(root.join("binary.md"), [0xff, 0xfe, 0xfd]).unwrap();
        fs::write(root.join("large.md"), vec![b'a'; MAX_USER_FILE as usize + 1]).unwrap();
        fs::create_dir(root.join("folder")).unwrap();
        cases(
            &root,
            "instructions",
            "missing.md",
            &["generate.settings.instructions", "missing.md"],
        );
        cases(
            &root,
            "instructions",
            "empty.md",
            &["generate.settings.instructions", "empty.md"],
        );
        cases(
            &root,
            "instructions",
            "binary.md",
            &["generate.settings.instructions", "UTF-8"],
        );
        cases(&root, "template", "large.md", &["generate.settings.template", "1 MiB"]);
        cases(&root, "template", "folder", &["generate.settings.template", "folder"]);
        cases(&root, "template", "", &["generate.settings.template", "invalid path"]);
        #[cfg(unix)]
        {
            use std::os::unix::fs::symlink;
            fs::write(root.join("real.md"), "real").unwrap();
            symlink(root.join("real.md"), root.join("linked.md")).unwrap();
            cases(
                &root,
                "instructions",
                "linked.md",
                &["generate.settings.instructions", "linked.md"],
            );
        }
        fs::remove_dir_all(root).unwrap();
    }

    fn cases(root: &Path, field: &str, value: &str, expected: &[&str]) {
        let mut settings = Map::new();
        settings.insert(field.into(), Value::String(value.into()));
        let error = generate_config(root, Value::Object(settings)).unwrap_err().to_string();
        for part in expected {
            assert!(error.contains(part), "{error} is missing {part}");
        }
    }

    #[test]
    fn generate_template_placeholders_are_checked() {
        let root = temp_dir("mmr-generate-placeholders-");
        let valid = "<head><title>{{TITLE}}</title>{{TITLE}}{{SUBTITLE}}{{SPEAKER_CSS}}{{SPEAKER_KEY}}</head><body>{{MINUTES_BODY}}{{TRANSCRIPT_BODY}}</body>";
        assert!(
            generate_config(
                &root,
                serde_json::json!({"template": write_template(&root, "valid.html", valid)})
            )
            .is_ok()
        );
        for (name, body, expected) in [
            ("no-minutes", "{{TRANSCRIPT_BODY}}", "MINUTES_BODY"),
            ("no-transcript", "{{MINUTES_BODY}}", "TRANSCRIPT_BODY"),
            (
                "two-minutes",
                "{{MINUTES_BODY}}{{MINUTES_BODY}}{{TRANSCRIPT_BODY}}",
                "MINUTES_BODY",
            ),
            (
                "two-transcript",
                "{{MINUTES_BODY}}{{TRANSCRIPT_BODY}}{{TRANSCRIPT_BODY}}",
                "TRANSCRIPT_BODY",
            ),
            (
                "unknown",
                "{{TITLE}}{{UNKNOWN_TOKEN}}{{MINUTES_BODY}}{{TRANSCRIPT_BODY}}",
                "UNKNOWN_TOKEN",
            ),
            ("lowercase-ok", "{{lowercase}}{{MINUTES_BODY}}{{TRANSCRIPT_BODY}}", ""),
        ] {
            let path = write_template(&root, &format!("{name}.html"), body);
            let result = generate_config(&root, serde_json::json!({"template": path}));
            if expected.is_empty() {
                assert!(result.is_ok(), "{name}: {:?}", result.err().map(|e| e.to_string()));
            } else {
                let error = result.unwrap_err().to_string();
                assert!(error.contains("generate.settings.template"), "{name}: {error}");
                assert!(error.contains(expected), "{name}: {error} is missing {expected}");
            }
        }
        fs::remove_dir_all(root).unwrap();
    }

    fn write_template(root: &Path, name: &str, body: &str) -> String {
        fs::write(root.join(name), body).unwrap();
        name.into()
    }

    fn destination_options_for(parent: &Path, settings: Value) -> Result<DestinationOptions> {
        let mut processing = ProcessingConfig::default();
        processing
            .destinations
            .insert("archive".into(), parent.to_string_lossy().into_owned());
        processing.destination.settings = settings.as_object().expect("settings object").clone();
        let config = Config::new(
            Some("/rec".into()),
            "A".into(),
            "2026-11-29".into(),
            "/c".into(),
            "/p".into(),
        );
        processing.validate(parent, &config, &config.recordings.clone().unwrap_or_default())?;
        Ok(processing.destination_options().clone())
    }

    #[test]
    fn destination_settings_default_to_stock_recordings_without_a_path_or_copy() {
        let root = temp_dir("mmr-destination-default-");
        let options = destination_options_for(&root, serde_json::json!({})).unwrap();
        assert_eq!(options.destination, RECORDINGS);
        assert!(options.path.is_none());
        assert!(!options.copy_recording);
        let options = destination_options_for(
            &root,
            serde_json::json!({
                "destination": "archive",
                "path": "{year}/{month}/{day}/{app}/{stem}{suffix}",
                "copy_recording": true
            }),
        )
        .unwrap();
        assert_eq!(options.destination, "archive");
        assert_eq!(
            options.path.as_deref(),
            Some("{year}/{month}/{day}/{app}/{stem}{suffix}")
        );
        assert!(options.copy_recording);
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn destination_settings_refuse_unknown_keys_ids_and_wrong_types() {
        let root = temp_dir("mmr-destination-invalid-");
        let cases = [
            (
                serde_json::json!({"tone": "brief"}),
                vec!["destination.settings", "tone"],
            ),
            (
                serde_json::json!({"destination": "missing"}),
                vec!["destination.settings.destination", "missing"],
            ),
            (
                serde_json::json!({"destination": 42}),
                vec!["destination.settings.destination"],
            ),
            (serde_json::json!({"path": 42}), vec!["destination.settings.path"]),
            (
                serde_json::json!({"copy_recording": "yes"}),
                vec!["destination.settings.copy_recording"],
            ),
        ];
        for (settings, expected) in cases {
            let error = destination_options_for(&root, settings).unwrap_err().to_string();
            for part in expected {
                assert!(error.contains(part), "{error} is missing {part}");
            }
        }
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn destination_patterns_check_placeholders_and_unsafe_paths() {
        let root = temp_dir("mmr-destination-patterns-");
        for (pattern, expected) in [
            ("", "must not be empty"),
            ("{year}/{bogus}{suffix}", "unknown placeholder {bogus}"),
            ("{year}/{{year}}{suffix}", "unknown placeholder"),
            ("{year}/{stem", "unclosed placeholder"),
            ("{year}/{stem}}", "unexpected }"),
            ("../{stem}{suffix}", "must not contain a . or .. path component"),
            ("/abs/{stem}{suffix}", "empty path component"),
            ("a//{stem}{suffix}", "empty path component"),
            ("a\\b/{stem}{suffix}", "backslashes or colons"),
            ("a:b/{stem}{suffix}", "backslashes or colons"),
            (".mmr-x/{stem}{suffix}", "reserved placement prefix"),
            ("CON/{stem}{suffix}", "reserved Windows device name"),
            ("com1.txt/{stem}{suffix}", "reserved Windows device name"),
            ("{stem}.", "dot or space"),
            ("{stem} ", "dot or space"),
        ] {
            let error = validate_destination_pattern(pattern).unwrap_err().to_string();
            assert!(error.contains(expected), "{pattern}: {error} is missing {expected}");
        }
        for pattern in [
            "{year}/{month}/{day}/{app}/{stem}{suffix}",
            "{stem}{suffix}",
            "reports/{year}-{month}-{day}/{app}/{stem}{suffix}",
            "{stem}-minutes{suffix}",
        ] {
            validate_destination_pattern(pattern).unwrap();
        }
        let tokens = DestinationTokens {
            year: "2026",
            month: "01",
            day: "02",
            app: "Meet-Us",
            stem: "2026-01-02_10-00-00_GoogleMeet",
            suffix: ".html",
        };
        let path = expand_destination_pattern("{year}/{month}/{day}/{app}/{stem}{suffix}", &tokens).unwrap();
        assert_eq!(path.as_str(), "2026/01/02/Meet-Us/2026-01-02_10-00-00_GoogleMeet.html");
        let tokens = DestinationTokens {
            stem: "2026-01-02_10-00-00_{year}",
            ..tokens
        };
        assert_eq!(
            expand_destination_pattern("{stem}{suffix}", &tokens).unwrap().as_str(),
            "2026-01-02_10-00-00_{year}.html"
        );
        for (app, expected) in [(".", "invalid path component"), (".mmr-x", "reserved placement prefix")] {
            let tokens = DestinationTokens { app, ..tokens };
            let error = expand_destination_pattern("{app}/{stem}{suffix}", &tokens)
                .unwrap_err()
                .to_string();
            assert!(error.contains(expected), "{app}: {error}");
        }
        assert_eq!(sanitize_destination_component("Meet:/\\*?\"<>|\u{1}"), "Meet----------");
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn a_custom_destination_script_keeps_its_raw_settings() {
        let root = temp_dir("mmr-destination-custom-");
        let mut processing = ProcessingConfig::default();
        processing.destination.script = Some("/config/archive.py".into());
        processing.destination.settings = serde_json::json!({"tone": "brief"}).as_object().unwrap().clone();
        let config = Config::new(
            Some("/rec".into()),
            "A".into(),
            "2026-11-29".into(),
            "/c".into(),
            "/p".into(),
        );
        processing
            .validate(&root, &config, &config.recordings.clone().unwrap_or_default())
            .unwrap();
        assert_eq!(processing.destination.settings["tone"], "brief");
        assert_eq!(processing.destination_options().destination, RECORDINGS);
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn show_paths_replies_are_parsed_strictly() {
        let base = if cfg!(windows) { r"C:\tmp" } else { "/tmp" };
        let line = |recordings: &str| format!("{}\n", serde_json::json!({"version": 1, "recordings": recordings}));
        let unicode = format!("{base}/会議");
        let reply = line(&unicode);
        assert_eq!(parse_show_paths(reply.as_bytes()).unwrap(), unicode);
        let crlf = line(&format!("{base}/a"));
        let crlf = crlf.trim_end_matches('\n').to_string() + "\r\n";
        assert_eq!(parse_show_paths(crlf.as_bytes()).unwrap(), format!("{base}/a"));
        let good = format!("{base}/a");
        let valid = line(&good);
        let cases = [
            ("not json\n".to_string(), "invalid reply"),
            (valid.trim_end_matches('\n').to_string(), "one line"),
            (format!("{valid}\n"), "more than one line"),
            (format!("{}{{\n", valid), "one line"),
            (
                format!("{}\n", serde_json::json!({"version": 2, "recordings": good})),
                "unsupported version",
            ),
            (
                format!("{}\n", serde_json::json!({"version": 1, "recordings": "relative"})),
                "invalid recordings folder",
            ),
            (
                format!(
                    "{}\n",
                    serde_json::json!({"version": 1, "recordings": format!("{base}/../a")})
                ),
                "parent component",
            ),
            (
                format!("{}\n", serde_json::json!({"version": 1, "recordings": ""})),
                "invalid recordings folder",
            ),
            (
                format!(
                    "{}\n",
                    serde_json::json!({"version": 1, "recordings": format!("{base}/a\nb")})
                ),
                "invalid recordings folder",
            ),
            (
                format!(
                    "{}\n",
                    serde_json::json!({"version": 1, "recordings": good, "extra": 1})
                ),
                "invalid reply",
            ),
            (
                format!("{}\n", serde_json::json!({"version": "1", "recordings": good})),
                "invalid reply",
            ),
        ];
        for (reply, expected) in cases {
            let error = parse_show_paths(reply.as_bytes()).unwrap_err().to_string();
            assert!(error.contains(expected), "{error} is missing {expected}");
        }
        let error = parse_show_paths(b"\xff\n").unwrap_err().to_string();
        assert!(error.contains("not UTF-8"), "{error}");
        let oversized = vec![b'a'; SHOW_PATHS_LIMIT + 1];
        let error = parse_show_paths(&oversized).unwrap_err().to_string();
        assert!(error.contains("256 KiB"), "{error}");
    }

    #[test]
    fn explicit_recordings_win_even_with_a_broken_override() {
        let root = temp_dir("mmr-explicit-recordings-");
        let recordings = root.join("recordings");
        fs::create_dir_all(&recordings).unwrap();
        let mut config = Config::new(
            Some(recordings.to_string_lossy().into_owned()),
            "A".into(),
            "2026-11-29".into(),
            "/c".into(),
            "/p".into(),
        );
        config.meeting_assistant = Some("relative-recorder".into());
        let resolved = resolve_recordings(&config).unwrap();
        assert_eq!(resolved, resolve_root(&recordings.to_string_lossy()).unwrap());
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn a_missing_installed_recorder_names_both_settings() {
        let root = temp_dir("mmr-missing-recorder-");
        let missing = root.join("missing-meeting-assistant").to_string_lossy().into_owned();
        let error = check_installed_recorder(&missing).unwrap_err().to_string();
        assert!(error.contains(RECORDER_HINT), "{error}");
        assert!(error.contains("\"recordings\""), "{error}");
        assert!(error.contains("\"meeting_assistant\""), "{error}");
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn a_broken_override_is_refused_without_falling_back() {
        let mut config = Config::new(None, "A".into(), "2026-11-29".into(), "/c".into(), "/p".into());
        config.meeting_assistant = Some("meeting-assistant".into());
        let error = resolve_recordings(&config).unwrap_err().to_string();
        assert!(error.contains("meeting_assistant"), "{error}");
        assert!(error.contains("absolute"), "{error}");
        config.meeting_assistant = Some("/no/such/meeting-assistant".into());
        let error = resolve_recordings(&config).unwrap_err().to_string();
        assert!(error.contains("meeting_assistant"), "{error}");
        assert!(error.contains("/no/such/meeting-assistant"), "{error}");
    }

    #[test]
    fn the_bundled_report_template_passes_placeholder_checks() {
        let template = crate::skill::FILES
            .iter()
            .find(|file| file.path == "assets/report_template.html")
            .map(|file| std::str::from_utf8(file.content).expect("template is UTF-8"))
            .expect("the skill carries assets/report_template.html");
        validate_template(template).unwrap();
    }

    #[test]
    fn transcription_language_codes_and_options_match_the_asr_script() {
        let source = crate::skill::FILES
            .iter()
            .find(|file| file.path == "scripts/transcribe.py")
            .map(|file| String::from_utf8_lossy(file.content))
            .expect("the skill carries scripts/transcribe.py");
        let cohere = source
            .lines()
            .find(|line| line.starts_with("COHERE_LANGS ="))
            .expect("COHERE_LANGS");
        for code in COHERE_LANGUAGES {
            assert!(cohere.contains(&format!("\"{code}\"")), "COHERE_LANGS lacks {code}");
        }
        let multi = source
            .lines()
            .find(|line| line.starts_with("SENSEVOICE_TO_COHERE ="))
            .expect("SENSEVOICE_TO_COHERE");
        for code in MULTI_LANGUAGES {
            assert!(
                multi.contains(&format!("\"{code}\":")),
                "SENSEVOICE_TO_COHERE lacks {code}"
            );
        }
        for option in ["--engine", "--diarizer", "--language", "--languages", "--diarize"] {
            assert!(
                source.contains(&format!("\"{option}\"")),
                "transcribe.py lacks {option}"
            );
        }
        let processing = crate::skill::FILES
            .iter()
            .find(|file| file.path == "processing/transcribe.py")
            .map(|file| String::from_utf8_lossy(file.content))
            .expect("the skill carries processing/transcribe.py");
        for option in ["--engine", "--diarizer", "--language", "--languages"] {
            assert!(
                processing.contains(&format!("\"{option}\"")),
                "processing/transcribe.py lacks {option}"
            );
        }
    }

    #[test]
    fn the_show_paths_command_uses_the_trusted_working_directory_and_environment() {
        let command = show_paths_command("/standin/meeting-assistant");
        let expected = crate::platform::trusted_working_directory();
        assert_eq!(command.get_current_dir(), Some(Path::new(&expected)));
        assert!(command.get_args().any(|arg| arg == "--show-paths"));
        #[cfg(windows)]
        {
            use std::ffi::OsStr;
            assert!(
                command
                    .get_envs()
                    .any(|(key, value)| key == OsStr::new("NoDefaultCurrentDirectoryInExePath")
                        && value == Some(OsStr::new("1")))
            );
        }
        if let Ok(current) = std::env::current_dir() {
            assert_ne!(command.get_current_dir(), Some(current.as_path()));
        }
    }
}
