//! Windows stage 2: the Claude plan, its private broker context and the MCP helper broker.

use std::collections::BTreeMap;
use std::ffi::OsString;
use std::fs;
use std::io::{self, BufRead, BufReader, BufWriter, Read, Write};
use std::path::{Component, Path, PathBuf, Prefix};
use std::time::Duration;

use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

use crate::config::GenerateOptions;
use crate::error::{Context, Error, Result};
use crate::files;
use crate::platform::windows::Directory;
use crate::platform::windows::confinement::{self, ConfinedCommand, Profile};
use crate::platform::windows::replacements::GrantGuard;
use crate::platform::windows::runtime::RuntimeLayout;
use crate::platform::windows::winfs;
use crate::protocol::RelativePath;
use crate::skill;
use crate::stages::{self, join};

/// The bundled skill helpers stage 2 may run on Windows. `propose_tiles.py` needs macOS modules.
pub const SCRIPTS: &[&str] = &[
    "assign_speakers.py",
    "build_html.py",
    "build_markdown.py",
    "build_name_refs.py",
    "check_frame.py",
    "crop_shared.py",
    "extract_frames.py",
    "lexicon.py",
];

/// The plan for stage 2's Claude on Windows.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct WindowsClaudePlan {
    pub argv: Vec<String>,
    pub settings_file: String,
    pub mcp_config: String,
    pub generator_dir: String,
    /// Runner-owned working folder for Claude, outside the generator folder.
    pub working_dir: String,
    /// Runner-owned TEMP, TMP and TMPDIR folder for Claude, outside the generator folder.
    pub temp_dir: String,
    pub expected_report: String,
    pub media_type: String,
    /// Where the broker records a fatal failure, outside the generator folder. The minutes program refuses the
    /// attempt when it exists.
    pub broker_failure: String,
}

/// Paths, profile and runtime copies used to write a Windows stage 2 plan.
pub struct PlanInput<'a> {
    pub claude: &'a str,
    /// The minutes program, whose `broker` command serves Claude's one tool.
    pub minutes_program: &'a str,
    pub skill: &'a str,
    pub generator_dir: &'a str,
    pub settings_file: &'a str,
    pub mcp_config: &'a str,
    pub context_file: &'a str,
    pub profile_name: &'a str,
    pub layout: &'a RuntimeLayout,
    pub cache_dir: Option<&'a str>,
    pub timeout_secs: u64,
    pub test_helpers: BTreeMap<String, String>,
}

/// The trusted settings file stage 2 passes to Claude on Windows: no native sandbox block.
pub fn windows_settings() -> Value {
    Value::Object(serde_json::Map::new())
}

fn windows_rule_folder(role: &str, folder: &str) -> Result<String> {
    stages::check_stage2_path(role, folder)?;
    if folder.is_empty() || folder.chars().any(char::is_control) {
        return Err(Error::new(format!("stage 2 {role} path {folder:?} is invalid")));
    }
    let path = Path::new(folder);
    let mut components = path.components();
    let letter = match components.next() {
        Some(Component::Prefix(prefix)) => match prefix.kind() {
            Prefix::Disk(letter) if letter.is_ascii_alphabetic() => letter.to_ascii_lowercase() as char,
            _ => {
                return Err(Error::new(format!(
                    "stage 2 {role} path {folder:?} must be a local absolute drive path"
                )));
            }
        },
        _ => {
            return Err(Error::new(format!(
                "stage 2 {role} path {folder:?} must be a local absolute drive path"
            )));
        }
    };
    if !matches!(components.next(), Some(Component::RootDir)) {
        return Err(Error::new(format!(
            "stage 2 {role} path {folder:?} must be a local absolute drive path"
        )));
    }
    let mut parts = Vec::new();
    for component in components {
        match component {
            Component::Normal(part) => {
                let text = part
                    .to_str()
                    .ok_or_else(|| Error::new(format!("stage 2 {role} path {folder:?} is not valid text")))?;
                if text.is_empty() {
                    return Err(Error::new(format!("stage 2 {role} path {folder:?} is not normalized")));
                }
                parts.push(text.to_string());
            }
            _ => {
                return Err(Error::new(format!("stage 2 {role} path {folder:?} is not normalized")));
            }
        }
    }
    let mut rule = format!("//{letter}");
    for part in parts {
        rule.push('/');
        rule.push_str(&part);
    }
    rule.push_str("/**");
    Ok(rule)
}

/// Builds the allowed tool rules for the generator folder, the installed skill and the MCP tool.
pub fn windows_allowed_tools(generator_dir: &str, skill: &str) -> Result<Vec<String>> {
    let generator_rule = windows_rule_folder("generator", generator_dir)?;
    let skill_rule = windows_rule_folder("skill", skill)?;
    Ok(vec![
        format!("Read({generator_rule})"),
        format!("Write({generator_rule})"),
        format!("Edit({generator_rule})"),
        format!("Read({skill_rule})"),
        "mcp__meeting_report__run_script".into(),
    ])
}

/// Builds Claude's argv for the Windows stage 2 plan.
#[allow(clippy::too_many_arguments)]
pub fn windows_claude_argv(
    claude: &str,
    prompt: &str,
    settings_file: &str,
    mcp_config: &str,
    generator_dir: &str,
    skill: &str,
    model: &str,
    max_budget_usd: f64,
) -> Result<Vec<String>> {
    let allowed = windows_allowed_tools(generator_dir, skill)?;
    let mut argv: Vec<String> = [
        claude,
        "-p",
        prompt,
        "--restricted",
        "--strict-mcp-config",
        "--mcp-config",
        mcp_config,
        "--tools",
        "Read,Write,Edit,Glob,Grep",
        "--settings",
        settings_file,
        "--permission-mode",
        "dontAsk",
        "--allowedTools",
    ]
    .map(String::from)
    .to_vec();
    argv.extend(allowed);
    argv.extend(
        [
            "--add-dir",
            skill,
            "--add-dir",
            generator_dir,
            "--model",
            model,
            "--max-budget-usd",
            &stages::number(max_budget_usd),
            "--output-format",
            "json",
            "--no-session-persistence",
        ]
        .map(String::from),
    );
    Ok(argv)
}

fn write_new_file(path: &str, content: &str) -> Result<()> {
    let mut file = crate::platform::create_private_file(path).context(|| format!("creating {path}"))?;
    file.write_all(content.as_bytes())
        .context(|| format!("writing {path}"))?;
    Ok(())
}

fn skill_cache_dir() -> PathBuf {
    if let Ok(value) = std::env::var("MEETING_REPORT_CACHE")
        && !value.trim().is_empty()
    {
        return PathBuf::from(value);
    }
    if let Ok(value) = std::env::var("XDG_CACHE_HOME")
        && !value.trim().is_empty()
    {
        return PathBuf::from(value).join("meeting-report");
    }
    PathBuf::from(crate::config::home())
        .join(".cache")
        .join("meeting-report")
}

/// Copies the existing name dictionary into the attempt's private cache folder, when present.
pub fn seed_lexicon(cache_dir: &str) -> Result<()> {
    Directory::open(Path::new(cache_dir)).context(|| format!("opening the private cache folder {cache_dir}"))?;
    let source = skill_cache_dir().join("lexicon.json");
    match fs::symlink_metadata(&source) {
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(()),
        Err(error) => Err(error).context(|| format!("reading {}", source.display())),
        Ok(_) => {
            let info = winfs::info_of(&source).context(|| format!("reading {}", source.display()))?;
            if !info.is_regular() || info.is_reparse() || info.links != 1 {
                return Err(Error::new(format!(
                    "the name dictionary {} is not a plain single-link file",
                    source.display()
                )));
            }
            let target = join(cache_dir, "lexicon.json");
            winfs::copy_file(&source, Path::new(&target), true)?;
            Ok(())
        }
    }
}

/// Writes the settings, MCP config and broker context and builds Claude's argv.
pub fn write_plan(
    input: &PlanInput<'_>,
    prompt: &str,
    options: &GenerateOptions,
    model: &str,
    max_budget_usd: f64,
) -> Result<WindowsClaudePlan> {
    let argv = windows_claude_argv(
        input.claude,
        prompt,
        input.settings_file,
        input.mcp_config,
        input.generator_dir,
        input.skill,
        model,
        max_budget_usd,
    )?;
    let program = absolute_local_path("minutes program", input.minutes_program)?;
    let program_text = program.to_string_lossy().into_owned();
    Directory::open(Path::new(input.generator_dir)).context(|| "opening the generator folder".into())?;
    Directory::open(Path::new(input.skill)).context(|| "opening the installed skill folder".into())?;
    let settings_path = Path::new(input.settings_file);
    let attempt = settings_path
        .parent()
        .ok_or_else(|| Error::new("the stage 2 settings file has no attempt folder"))?;
    let attempt_text = attempt.to_string_lossy().into_owned();
    let working_dir = join(&attempt_text, "claude");
    let temp_dir = join(&attempt_text, "claude-tmp");
    let generator = Path::new(input.generator_dir);
    if path_below(Path::new(&working_dir), generator) || path_below(Path::new(&temp_dir), generator) {
        return Err(Error::new(
            "Claude's working folder and temp folder must be outside the generator folder",
        ));
    }
    Directory::ensure(Path::new(&working_dir)).context(|| "making Claude's working folder".into())?;
    Directory::ensure(Path::new(&temp_dir)).context(|| "making Claude's temp folder".into())?;
    let context = BrokerContext {
        version: 1,
        profile: input.profile_name.to_string(),
        skill_dir: input.skill.to_string(),
        generator_dir: input.generator_dir.to_string(),
        venv_python: input.layout.venv_python.clone(),
        ffmpeg_bin: input.layout.ffmpeg_bin.clone(),
        ffprobe_bin: input.layout.ffprobe_bin.clone(),
        cache_dir: input.cache_dir.map(str::to_string),
        timeout_secs: input.timeout_secs,
        test_helpers: input.test_helpers.clone(),
    };
    validate_context(&context)?;
    write_new_file(
        input.settings_file,
        &(serde_json::to_string(&windows_settings())? + "\n"),
    )?;
    let mcp = json!({
        "mcpServers": {
            "meeting_report": {
                "command": program_text,
                "args": ["broker", input.context_file],
                "env": {"NoDefaultCurrentDirectoryInExePath": "1"}
            }
        }
    });
    write_new_file(input.mcp_config, &(files::to_json(&mcp, 2) + "\n"))?;
    write_new_file(input.context_file, &(files::to_json(&context, 2) + "\n"))?;
    Ok(WindowsClaudePlan {
        argv,
        settings_file: input.settings_file.to_string(),
        mcp_config: input.mcp_config.to_string(),
        generator_dir: input.generator_dir.to_string(),
        working_dir,
        temp_dir,
        expected_report: join(input.generator_dir, options.format.report_name()),
        media_type: options.format.media_type().to_string(),
        broker_failure: broker_failure_path(input.context_file),
    })
}

const MAX_MESSAGE: usize = 1024 * 1024;
const MAX_CONTEXT: u64 = 1024 * 1024;
const MAX_ARGS: usize = 64;
const MAX_ARG_BYTES: usize = 16 * 1024;
const MAX_RESULT_STDOUT: usize = 128 * 1024;
const MAX_RESULT_STDERR: usize = 64 * 1024;
const MAX_TIMEOUT_SECS: u64 = 24 * 60 * 60;
const MAX_SCAN_DEPTH: usize = 32;
// Checked against the bundled helpers: they write .json, .npz, .jpg, .html, .md and .tmp files
// (and report/html artifacts under their given --out names); none creates these extensions itself.
const FORBIDDEN_GENERATOR_EXTENSIONS: &[&str] = &[
    "exe", "com", "cmd", "bat", "ps1", "vbs", "vbe", "js", "jse", "wsf", "wsh", "msc", "scr", "pif", "cpl", "lnk",
    "dll",
];
const PROBE_HELPERS: &[&str] = &["probe_net.py", "probe_ok.py", "probe_read.py", "probe_write.py"];

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct BrokerContext {
    version: u8,
    profile: String,
    skill_dir: String,
    generator_dir: String,
    venv_python: String,
    ffmpeg_bin: String,
    ffprobe_bin: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    cache_dir: Option<String>,
    timeout_secs: u64,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    test_helpers: BTreeMap<String, String>,
}

fn absolute_local_path(role: &str, path: &str) -> Result<PathBuf> {
    if path.is_empty() || path.chars().any(|character| character.is_control()) {
        return Err(Error::new(format!("broker context {role} path is invalid")));
    }
    let candidate = PathBuf::from(path);
    if !winfs::is_local_drive_path(&candidate) {
        return Err(Error::new(format!(
            "broker context {role} path {path} is not a local absolute drive path"
        )));
    }
    for component in candidate.components() {
        if matches!(
            component,
            std::path::Component::CurDir | std::path::Component::ParentDir
        ) {
            return Err(Error::new(format!(
                "broker context {role} path {path} is not normalized"
            )));
        }
    }
    Ok(candidate)
}

fn validate_context(context: &BrokerContext) -> Result<()> {
    if context.version != 1 {
        return Err(Error::new("unsupported broker context version"));
    }
    if context.timeout_secs == 0 || context.timeout_secs > MAX_TIMEOUT_SECS {
        return Err(Error::new("broker context timeout is out of range"));
    }
    if !context.test_helpers.is_empty() && !context.profile.starts_with("MeetingMinutesRunner.Test.") {
        return Err(Error::new("test helpers are only allowed in a temporary test profile"));
    }
    let skill = absolute_local_path("skill", &context.skill_dir)?;
    let generator = absolute_local_path("generator", &context.generator_dir)?;
    let python = absolute_local_path("python", &context.venv_python)?;
    let ffmpeg = absolute_local_path("ffmpeg", &context.ffmpeg_bin)?;
    let ffprobe = absolute_local_path("ffprobe", &context.ffprobe_bin)?;
    Directory::open(&skill).context(|| "opening the installed skill folder".into())?;
    Directory::open(Path::new(&join(&context.skill_dir, "scripts")))
        .context(|| "opening the installed skill's scripts folder".into())?;
    Directory::open(&generator).context(|| "opening the generator folder".into())?;
    for (role, path) in [("python", &python), ("ffmpeg", &ffmpeg), ("ffprobe", &ffprobe)] {
        let info = winfs::info_of(path).context(|| format!("reading the {role} runtime file"))?;
        if !info.is_regular() || info.is_reparse() {
            return Err(Error::new(format!(
                "the {role} runtime path {} is not a plain file",
                path.display()
            )));
        }
    }
    if let Some(cache_dir) = &context.cache_dir {
        let cache = absolute_local_path("cache", cache_dir)?;
        Directory::open(&cache).context(|| "opening the generator cache folder".into())?;
    }
    let generator_canonical = winfs::canonical_local(&generator)?;
    let generator_text = generator_canonical.to_string_lossy().to_ascii_lowercase();
    for (name, path) in &context.test_helpers {
        if !PROBE_HELPERS.contains(&name.as_str()) {
            return Err(Error::new(format!("unsupported test helper {name:?}")));
        }
        let helper = absolute_local_path("test helper", path)?;
        let info = winfs::info_of(&helper).context(|| format!("reading test helper {path}"))?;
        if !info.is_regular() || info.is_reparse() || info.links != 1 {
            return Err(Error::new(format!(
                "test helper {path} is not a plain single-link file"
            )));
        }
        let canonical = winfs::canonical_local(&helper)?;
        let text = canonical.to_string_lossy().to_ascii_lowercase();
        if text == generator_text
            || text.starts_with(&format!("{generator_text}\\"))
            || text.starts_with(&format!("{generator_text}/"))
        {
            return Err(Error::new(format!(
                "test helper {path} must live outside the generator folder"
            )));
        }
    }
    Ok(())
}

fn load_context(context_file: &str) -> Result<(BrokerContext, Profile)> {
    let path = absolute_local_path("context", context_file)?;
    let parent = path
        .parent()
        .ok_or_else(|| Error::new("the broker context file has no parent folder"))?;
    let name = path
        .file_name()
        .ok_or_else(|| Error::new("the broker context file has no name"))?
        .to_string_lossy()
        .into_owned();
    let directory = Directory::open(parent)?;
    let relative = RelativePath::new(name)?;
    let file = directory.trusted_input(&relative, MAX_CONTEXT)?;
    let mut bytes = Vec::new();
    file.take(MAX_CONTEXT + 1).read_to_end(&mut bytes)?;
    if bytes.len() as u64 > MAX_CONTEXT {
        return Err(Error::new("the broker context exceeds the size limit"));
    }
    let context: BrokerContext = serde_json::from_slice(&bytes).context(|| "reading the broker context".into())?;
    validate_context(&context)?;
    let profile = confinement::existing_profile(&context.profile)?;
    Ok((context, profile))
}

fn resolve_script(context: &BrokerContext, script: &str) -> Result<PathBuf> {
    if SCRIPTS.contains(&script) {
        let relative_text = format!("scripts/{script}");
        let bundled = skill::FILES
            .iter()
            .find(|file| file.path == relative_text)
            .ok_or_else(|| Error::new(format!("the bundled skill does not carry {script}")))?;
        let directory = Directory::open(Path::new(&context.skill_dir))?;
        let relative = RelativePath::new(relative_text)?;
        let file = directory.trusted_input(&relative, 8 * 1024 * 1024)?;
        let mut content = Vec::new();
        file.take(8 * 1024 * 1024 + 1).read_to_end(&mut content)?;
        if content.len() as u64 > 8 * 1024 * 1024 || content != bundled.content {
            return Err(Error::new(format!(
                "the installed skill script {script} differs from the bundled one"
            )));
        }
        return Ok(PathBuf::from(join(&join(&context.skill_dir, "scripts"), script)));
    }
    if let Some(path) = context.test_helpers.get(script) {
        if !PROBE_HELPERS.contains(&script) {
            return Err(Error::new(format!("test helper {script} is not allowed")));
        }
        return Ok(PathBuf::from(path));
    }
    Err(Error::new(format!("unknown script {script:?}")))
}

fn bounded_text(bytes: &[u8], max: usize) -> (String, bool) {
    if bytes.len() > max {
        let start = bytes.len() - max;
        (String::from_utf8_lossy(&bytes[start..]).into_owned(), true)
    } else {
        (String::from_utf8_lossy(bytes).into_owned(), false)
    }
}

fn scan_folder(folder: &Path, depth: usize) -> Result<()> {
    if depth > MAX_SCAN_DEPTH {
        return Err(Error::new(format!(
            "generator scan exceeded its depth limit of {MAX_SCAN_DEPTH} at {}",
            folder.display()
        )));
    }
    let info = winfs::info_of(folder)?;
    if info.is_reparse() {
        return Err(Error::new(format!(
            "generator folder {} is a link or reparse point",
            folder.display()
        )));
    }
    if !info.is_dir() {
        return Err(Error::new(format!(
            "generator path {} is not a plain folder",
            folder.display()
        )));
    }
    let entries = fs::read_dir(folder).context(|| format!("reading {}", folder.display()))?;
    for entry in entries {
        let entry = entry.context(|| format!("reading {}", folder.display()))?;
        let path = entry.path();
        let name = entry.file_name().to_string_lossy().to_ascii_lowercase();
        let trimmed = name.trim_end_matches([' ', '.']);
        if let Some((_, extension)) = trimmed.rsplit_once('.')
            && FORBIDDEN_GENERATOR_EXTENSIONS.contains(&extension)
        {
            return Err(Error::new(format!(
                "generator contains an executable or script file: {}",
                path.display()
            )));
        }
        let info = winfs::info_of(&path)?;
        if info.is_reparse() {
            return Err(Error::new(format!(
                "generator contains a link or reparse point: {}",
                path.display()
            )));
        }
        if info.is_dir() {
            scan_folder(&path, depth + 1)?;
        } else if info.is_regular() {
            if info.links != 1 {
                return Err(Error::new(format!(
                    "generator contains a hard link with {} links: {}",
                    info.links,
                    path.display()
                )));
            }
        } else {
            return Err(Error::new(format!(
                "generator contains a non-disk entry: {}",
                path.display()
            )));
        }
    }
    Ok(())
}

struct ScriptOutput {
    exit_code: i32,
    stdout: String,
    stderr: String,
    truncated: bool,
}

struct ToolFailure {
    message: String,
    fatal: bool,
}

impl ToolFailure {
    fn ordinary(message: impl Into<String>) -> ToolFailure {
        ToolFailure {
            message: message.into(),
            fatal: false,
        }
    }

    fn fatal(message: impl Into<String>) -> ToolFailure {
        ToolFailure {
            message: message.into(),
            fatal: true,
        }
    }
}

fn execute_script(
    context: &BrokerContext,
    profile: &Profile,
    script: &str,
    args: &[String],
) -> std::result::Result<ScriptOutput, ToolFailure> {
    let script_path = resolve_script(context, script).map_err(|error| ToolFailure::ordinary(error.to_string()))?;
    profile
        .empty_folder()
        .map_err(|error| ToolFailure::ordinary(error.to_string()))?;
    let writes: Vec<String> = std::iter::once(context.generator_dir.clone())
        .chain(context.cache_dir.iter().cloned())
        .collect();
    let _grants =
        GrantGuard::apply(profile.sid(), &[], &writes).map_err(|error| ToolFailure::ordinary(error.to_string()))?;
    let mut arguments: Vec<OsString> = vec![
        OsString::from("-B"),
        OsString::from("-E"),
        OsString::from("-s"),
        OsString::from("-X"),
        OsString::from("utf8"),
        script_path.into_os_string(),
    ];
    arguments.extend(args.iter().map(OsString::from));
    let mut environment = Vec::new();
    let media = Path::new(&context.ffmpeg_bin)
        .parent()
        .map(|folder| folder.to_string_lossy().into_owned())
        .unwrap_or_default();
    if !media.is_empty() {
        environment.push((OsString::from("PATH"), OsString::from(media)));
    }
    if let Some(cache_dir) = &context.cache_dir {
        environment.push((OsString::from("MEETING_REPORT_CACHE"), OsString::from(cache_dir)));
    }
    let command = ConfinedCommand {
        program: PathBuf::from(&context.venv_python),
        arguments,
        working_directory: PathBuf::from(&context.generator_dir),
        environment,
    };
    let generator = Path::new(&context.generator_dir);
    let completed = confinement::run_confined(
        profile,
        &command,
        b"",
        Duration::from_secs(context.timeout_secs),
        &|| false,
    );
    let completed = match completed {
        Ok(Some(completed)) => completed,
        Ok(None) => {
            if let Err(scan) = scan_folder(generator, 0) {
                return Err(ToolFailure::fatal(format!(
                    "the helper did not finish; generator link scan also failed: {scan}"
                )));
            }
            return Err(ToolFailure::ordinary("the helper did not finish"));
        }
        Err(error) => {
            if let Err(scan) = scan_folder(generator, 0) {
                return Err(ToolFailure::fatal(format!(
                    "{}; generator link scan also failed: {scan}",
                    error
                )));
            }
            return Err(ToolFailure::ordinary(error.to_string()));
        }
    };
    scan_folder(generator, 0).map_err(|error| ToolFailure::fatal(format!("generator link scan failed: {error}")))?;
    let (stdout, stdout_truncated) = bounded_text(&completed.stdout, MAX_RESULT_STDOUT);
    let (stderr, stderr_truncated) = bounded_text(&completed.stderr, MAX_RESULT_STDERR);
    Ok(ScriptOutput {
        exit_code: completed.code,
        stdout,
        stderr,
        truncated: stdout_truncated || stderr_truncated,
    })
}

fn error_response(id: Value, code: i64, message: impl Into<String>) -> Value {
    json!({
        "jsonrpc": "2.0",
        "id": id,
        "error": {"code": code, "message": message.into()}
    })
}

fn success_response(id: Value, result: Value) -> Value {
    json!({"jsonrpc": "2.0", "id": id, "result": result})
}

struct Broker {
    context: BrokerContext,
    profile: Profile,
    script_names: Vec<String>,
    fatal: bool,
    fatal_reason: Option<String>,
}

impl Broker {
    fn new(context: BrokerContext, profile: Profile) -> Broker {
        let mut script_names: Vec<String> = SCRIPTS.iter().map(|name| name.to_string()).collect();
        script_names.extend(context.test_helpers.keys().cloned());
        script_names.sort();
        Broker {
            context,
            profile,
            script_names,
            fatal: false,
            fatal_reason: None,
        }
    }

    fn tool_definition(&self) -> Value {
        json!({
            "name": "run_script",
            "description": "Run one bundled meeting-report helper script with string arguments inside the Windows AppContainer with no network and no shell. The generator folder is the working folder and the only writable folder.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "script": {"type": "string", "description": "The helper script filename under the skill's scripts folder.", "enum": self.script_names},
                    "args": {"type": "array", "items": {"type": "string"}, "description": "Separate argv strings passed to the helper."}
                },
                "required": ["script"],
                "additionalProperties": false
            }
        })
    }

    fn call_tool(&mut self, params: Value) -> std::result::Result<Value, (i64, String)> {
        let object = params
            .as_object()
            .ok_or_else(|| (-32602, "tools/call params must be an object".to_string()))?;
        for key in object.keys() {
            if !matches!(key.as_str(), "name" | "arguments" | "_meta") {
                return Err((-32602, format!("unknown tools/call field {key:?}")));
            }
        }
        let name = object
            .get("name")
            .and_then(Value::as_str)
            .ok_or_else(|| (-32602, "tools/call needs a tool name".to_string()))?;
        if name != "run_script" {
            return Err((-32602, format!("unknown tool {name:?}")));
        }
        let arguments = object
            .get("arguments")
            .and_then(Value::as_object)
            .ok_or_else(|| (-32602, "run_script arguments must be an object".to_string()))?;
        for key in arguments.keys() {
            if !matches!(key.as_str(), "script" | "args") {
                return Err((-32602, format!("unknown run_script field {key:?}")));
            }
        }
        let script = arguments
            .get("script")
            .and_then(Value::as_str)
            .ok_or_else(|| (-32602, "run_script needs a script name".to_string()))?;
        if !SCRIPTS.contains(&script) && !self.context.test_helpers.contains_key(script) {
            return Err((-32602, format!("unknown script {script:?}")));
        }
        let args: Vec<String> = match arguments.get("args") {
            None => Vec::new(),
            Some(value) => value
                .as_array()
                .ok_or_else(|| (-32602, "run_script args must be a list of strings".to_string()))?
                .iter()
                .map(|item| {
                    item.as_str()
                        .map(str::to_owned)
                        .ok_or_else(|| (-32602, "run_script args must be strings".to_string()))
                })
                .collect::<std::result::Result<_, _>>()?,
        };
        if args.len() > MAX_ARGS {
            return Err((-32602, format!("run_script takes at most {MAX_ARGS} arguments")));
        }
        for arg in &args {
            if arg.len() > MAX_ARG_BYTES {
                return Err((-32602, format!("a run_script argument exceeds {MAX_ARG_BYTES} bytes")));
            }
        }
        match execute_script(&self.context, &self.profile, script, &args) {
            Ok(output) => {
                let payload = json!({
                    "exit_code": output.exit_code,
                    "stdout": output.stdout,
                    "stderr": output.stderr,
                    "truncated": output.truncated
                });
                let text = serde_json::to_string(&payload).unwrap_or_else(|_| "{}".into());
                Ok(json!({
                    "content": [{"type": "text", "text": text}],
                    "isError": output.exit_code != 0
                }))
            }
            Err(failure) => {
                if failure.fatal {
                    self.fatal = true;
                    self.fatal_reason = Some(failure.message.clone());
                }
                Ok(json!({
                    "content": [{"type": "text", "text": failure.message}],
                    "isError": true
                }))
            }
        }
    }

    fn handle_line(&mut self, line: &str) -> Option<Value> {
        let value: Value = match serde_json::from_str(line) {
            Ok(value) => value,
            Err(error) => return Some(error_response(Value::Null, -32700, format!("invalid JSON: {error}"))),
        };
        let Some(object) = value.as_object() else {
            return Some(error_response(
                Value::Null,
                -32600,
                "a JSON-RPC request must be an object",
            ));
        };
        let id = object.get("id").cloned().unwrap_or(Value::Null);
        for key in object.keys() {
            if !matches!(key.as_str(), "jsonrpc" | "id" | "method" | "params") {
                return Some(error_response(id, -32600, format!("unknown request field {key:?}")));
            }
        }
        if object.get("jsonrpc").and_then(Value::as_str) != Some("2.0") {
            return Some(error_response(id, -32600, "jsonrpc must be \"2.0\""));
        }
        if let Some(id) = object.get("id")
            && !(id.is_string() || id.is_number() || id.is_null())
        {
            return Some(error_response(Value::Null, -32600, "id must be a string or number"));
        }
        let Some(method) = object.get("method").and_then(Value::as_str) else {
            return Some(error_response(id, -32600, "a request needs a method"));
        };
        let id_present = object.contains_key("id");
        let params = object.get("params").cloned().unwrap_or(Value::Null);
        if !id_present {
            return None;
        }
        let result = match method {
            "initialize" => {
                let protocol = match &params {
                    Value::Null => None,
                    Value::Object(map) => {
                        for key in map.keys() {
                            if !matches!(
                                key.as_str(),
                                "protocolVersion" | "capabilities" | "clientInfo" | "_meta"
                            ) {
                                return Some(error_response(id, -32602, format!("unknown initialize field {key:?}")));
                            }
                        }
                        match map.get("protocolVersion") {
                            None => None,
                            Some(value) => match value.as_str() {
                                Some(text) => Some(text.to_string()),
                                None => {
                                    return Some(error_response(id, -32602, "protocolVersion must be a string"));
                                }
                            },
                        }
                    }
                    _ => {
                        return Some(error_response(id, -32602, "initialize params must be an object"));
                    }
                };
                Ok(json!({
                    "protocolVersion": protocol.unwrap_or_else(|| "2025-06-18".into()),
                    "capabilities": {"tools": {}},
                    "serverInfo": {"name": "meeting-minutes-runner", "version": env!("CARGO_PKG_VERSION")}
                }))
            }
            "initialized" | "notifications/initialized" => Ok(json!({})),
            "ping" => {
                if !matches!(params, Value::Null) && !params.as_object().is_some_and(|map| map.is_empty()) {
                    return Some(error_response(id, -32602, "ping takes no params"));
                }
                Ok(json!({}))
            }
            "tools/list" => {
                if !matches!(params, Value::Null) && !params.as_object().is_some_and(|map| map.is_empty()) {
                    return Some(error_response(id, -32602, "tools/list takes no params"));
                }
                Ok(json!({"tools": [self.tool_definition()]}))
            }
            "tools/call" => self.call_tool(params),
            other => Err((-32601, format!("unknown method {other:?}"))),
        };
        Some(match result {
            Ok(result) => success_response(id, result),
            Err((code, message)) => error_response(id, code, message),
        })
    }
}

enum Frame {
    Eof,
    Line(Vec<u8>),
    TooLong,
}

fn read_frame(reader: &mut impl BufRead, max: usize) -> io::Result<Frame> {
    let mut buffer = Vec::new();
    let mut too_long = false;
    loop {
        let available = reader.fill_buf()?;
        if available.is_empty() {
            if buffer.is_empty() && !too_long {
                return Ok(Frame::Eof);
            }
            return Ok(if too_long { Frame::TooLong } else { Frame::Line(buffer) });
        }
        if let Some(position) = available.iter().position(|byte| *byte == b'\n') {
            let chunk = &available[..position];
            if !too_long {
                if buffer.len() + chunk.len() > max {
                    too_long = true;
                    buffer.clear();
                } else {
                    buffer.extend_from_slice(chunk);
                }
            }
            reader.consume(position + 1);
            return Ok(if too_long { Frame::TooLong } else { Frame::Line(buffer) });
        }
        let count = available.len();
        if !too_long {
            if buffer.len() + count > max {
                too_long = true;
                buffer.clear();
            } else {
                buffer.extend_from_slice(available);
            }
        }
        reader.consume(count);
    }
}

fn path_below(path: &Path, root: &Path) -> bool {
    let path = path.to_string_lossy().replace('/', "\\").to_ascii_lowercase();
    let root = root.to_string_lossy().replace('/', "\\").to_ascii_lowercase();
    let root = root.trim_end_matches('\\');
    if root.is_empty() {
        return false;
    }
    path == root || path.starts_with(&format!("{root}\\"))
}

fn probe_canonical(path: &str, role: &str) -> Result<PathBuf> {
    let canonical = fs::canonicalize(path).context(|| format!("resolving the probe {role} path {path}"))?;
    super::plain_path(canonical).context(|| format!("resolving the probe {role} path {path}"))
}

/// Refuses probe inputs whose venv, Python base or skill are outside the system temporary folder
/// or the runner's confined runtime folder, so the probe never grants access to a person's folders.
pub fn validate_probe_paths(venv_python: &str, python_base: &str, skill: &str) -> Result<()> {
    let mut roots = Vec::new();
    let temp = fs::canonicalize(std::env::temp_dir()).context(|| "resolving the system temporary folder".into())?;
    roots.push(super::plain_path(temp)?);
    let support = super::support_dir();
    let confined = crate::platform::windows::runtime::confined_root(&support);
    if let Ok(root) = fs::canonicalize(&confined) {
        roots.push(super::plain_path(root)?);
    }
    let python = Path::new(venv_python);
    let venv = python
        .parent()
        .and_then(Path::parent)
        .ok_or_else(|| Error::new(format!("the probe venv python {venv_python} has no venv folder")))?;
    let entries = [
        ("venv python", venv_python.to_string()),
        ("venv folder", venv.to_string_lossy().into_owned()),
        ("Python base", python_base.to_string()),
        ("skill", skill.to_string()),
    ];
    for (role, path) in entries {
        let resolved = probe_canonical(&path, role)?;
        if !roots.iter().any(|root| path_below(&resolved, root)) {
            return Err(Error::new(format!(
                "the probe {role} path {path} is not below the system temporary folder or the runner's confined runtime folder; pass copied runtime and skill folders under a temporary folder"
            )));
        }
    }
    Ok(())
}

/// The file a broker writes when it stops on a fatal failure: beside its context, in the attempt and outside the
/// generator folder that Claude can write.
pub fn broker_failure_path(context_file: &str) -> String {
    Path::new(context_file)
        .with_file_name("stage2-broker-failure.txt")
        .to_string_lossy()
        .into_owned()
}

/// Checks the generator folder for links, reparse points and executable or script files, as the broker does after
/// each call. The minutes program runs it again before it accepts a report.
pub fn check_generator_folder(generator: &Path) -> Result<()> {
    scan_folder(generator, 0)
}

/// Runs the broker on stdio with the given context file. A fatal failure is also written to
/// [`broker_failure_path`] so that the minutes program refuses the attempt.
pub fn run_broker(context_file: &str) -> u8 {
    let (context, profile) = match load_context(context_file) {
        Ok(loaded) => loaded,
        Err(error) => {
            eprintln!("broker: {error}");
            return 2;
        }
    };
    let mut broker = Broker::new(context, profile);
    let stdin = io::stdin();
    let stdout = io::stdout();
    let mut reader = BufReader::new(stdin.lock());
    let mut writer = BufWriter::new(stdout.lock());
    loop {
        let frame = match read_frame(&mut reader, MAX_MESSAGE) {
            Ok(frame) => frame,
            Err(error) => {
                eprintln!("broker: reading stdin: {error}");
                return 1;
            }
        };
        let response = match frame {
            Frame::Eof => break,
            Frame::TooLong => Some(error_response(
                Value::Null,
                -32600,
                format!("message exceeds {MAX_MESSAGE} bytes"),
            )),
            Frame::Line(bytes) => match String::from_utf8(bytes) {
                Ok(line) if line.trim().is_empty() => None,
                Ok(line) => broker.handle_line(&line),
                Err(_) => Some(error_response(Value::Null, -32700, "message is not valid UTF-8")),
            },
        };
        if let Some(response) = response {
            let line = match serde_json::to_string(&response) {
                Ok(line) => line,
                Err(error) => {
                    eprintln!("broker: encoding response: {error}");
                    return 1;
                }
            };
            if let Err(error) = writeln!(writer, "{line}").and_then(|()| writer.flush()) {
                eprintln!("broker: writing stdout: {error}");
                return 1;
            }
        }
        if broker.fatal {
            let reason = broker
                .fatal_reason
                .clone()
                .unwrap_or_else(|| "the broker stopped on a fatal failure".into());
            if let Err(error) = fs::write(broker_failure_path(context_file), &reason) {
                eprintln!("broker: recording the failure: {error}");
            }
            return 1;
        }
    }
    0
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::error::Error;

    #[test]
    fn the_windows_claude_argv_and_settings_are_golden() {
        let argv = windows_claude_argv(
            r"C:\tools\claude.exe",
            "PROMPT",
            r"C:\MMR\attempt\claude-settings.json",
            r"C:\MMR\attempt\stage2-mcp.json",
            r"C:\MMR\attempt\generator",
            r"C:\MMR\meeting-report",
            "opus",
            10.0,
        )
        .unwrap();
        let expected = [
            r"C:\tools\claude.exe",
            "-p",
            "PROMPT",
            "--restricted",
            "--strict-mcp-config",
            "--mcp-config",
            r"C:\MMR\attempt\stage2-mcp.json",
            "--tools",
            "Read,Write,Edit,Glob,Grep",
            "--settings",
            r"C:\MMR\attempt\claude-settings.json",
            "--permission-mode",
            "dontAsk",
            "--allowedTools",
            "Read(//c/MMR/attempt/generator/**)",
            "Write(//c/MMR/attempt/generator/**)",
            "Edit(//c/MMR/attempt/generator/**)",
            "Read(//c/MMR/meeting-report/**)",
            "mcp__meeting_report__run_script",
            "--add-dir",
            r"C:\MMR\meeting-report",
            "--add-dir",
            r"C:\MMR\attempt\generator",
            "--model",
            "opus",
            "--max-budget-usd",
            "10",
            "--output-format",
            "json",
            "--no-session-persistence",
        ];
        assert_eq!(argv, expected);
        let settings = windows_settings();
        assert_eq!(serde_json::to_string(&settings).unwrap(), "{}");
    }

    #[test]
    fn bounded_excerpts_keep_the_tail_and_mark_truncation() {
        let (text, truncated) = bounded_text(b"short", 16);
        assert_eq!((text.as_str(), truncated), ("short", false));
        let (text, truncated) = bounded_text("日本語".as_bytes(), 4);
        assert!(truncated);
        assert!(text.ends_with('語') || text.contains('語'), "{text}");
    }

    #[test]
    fn test_helpers_are_refused_for_the_production_profile() {
        let mut helpers = BTreeMap::new();
        helpers.insert("probe_ok.py".to_string(), r"C:\fixture\probe_ok.py".to_string());
        let context = BrokerContext {
            version: 1,
            profile: confinement::PRODUCTION_PROFILE_NAME.to_string(),
            skill_dir: r"C:\skill".into(),
            generator_dir: r"C:\attempt\generator".into(),
            venv_python: r"C:\runtime\python.exe".into(),
            ffmpeg_bin: r"C:\runtime\ffmpeg.exe".into(),
            ffprobe_bin: r"C:\runtime\ffprobe.exe".into(),
            cache_dir: None,
            timeout_secs: 60,
            test_helpers: helpers,
        };
        let error = validate_context(&context).unwrap_err().to_string();
        assert!(error.contains("temporary test profile"), "{error}");
    }

    #[test]
    fn windows_stage2_rules_refuse_rule_breaking_characters_and_relative_paths() {
        let message = |error: Error| {
            let text = error.to_string();
            for character in "()[],{}".chars() {
                assert!(text.contains(character), "{text} lacks {character}");
            }
            text
        };
        for path in [
            r"C:\MMR\job(a",
            r"C:\MMR\job)a",
            r"C:\MMR\job,a",
            r"C:\MMR\job[a",
            r"C:\MMR\job]a",
            r"C:\MMR\job{a",
            r"C:\MMR\job}a",
        ] {
            message(
                windows_claude_argv(
                    r"C:\tools\claude.exe",
                    "PROMPT",
                    r"C:\MMR\settings.json",
                    r"C:\MMR\mcp.json",
                    path,
                    r"C:\MMR\meeting-report",
                    "opus",
                    10.0,
                )
                .unwrap_err(),
            );
        }
        message(
            windows_claude_argv(
                r"C:\tools\claude.exe",
                "PROMPT",
                r"C:\MMR\settings.json",
                r"C:\MMR\mcp.json",
                r"C:\MMR\generator",
                r"C:\MMR\skill(x",
                "opus",
                10.0,
            )
            .unwrap_err(),
        );
        assert!(
            windows_claude_argv(
                r"C:\tools\claude.exe",
                "PROMPT",
                r"C:\MMR\settings.json",
                r"C:\MMR\mcp.json",
                r"relative\generator",
                r"C:\MMR\meeting-report",
                "opus",
                10.0,
            )
            .is_err()
        );
        assert!(
            windows_claude_argv(
                r"C:\tools\claude.exe",
                "PROMPT",
                r"C:\MMR\settings.json",
                r"C:\MMR\mcp.json",
                r"\\server\share\generator",
                r"C:\MMR\meeting-report",
                "opus",
                10.0,
            )
            .is_err()
        );
    }
}
