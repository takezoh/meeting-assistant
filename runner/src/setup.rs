//! The setup flow shared by Windows and macOS: check what is ready, report what only the person can do,
//! and on Windows install the recorder, runner, skill and environment in the order their results decide.
//! The operating-system work sits behind [`SetupPort`]; tests use the in-memory port below.

use std::path::Path;

use crate::config::RECORDER_HINT;
use crate::error::Result;

const COHERE_MODEL: &str = "CohereLabs/cohere-transcribe-03-2026";
const PYANNOTE_MODEL: &str = "pyannote/speaker-diarization-community-1";

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SetupMode {
    /// Look and report only; change no file, setting, log, registry value, download or process.
    Check,
    /// Do what can be done and report the rest.
    Apply,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Platform {
    Windows,
    Mac,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RecorderCheck {
    Ready {
        detail: String,
    },
    /// Windows: `--assistant` names a payload whose installed copy differs; apply runs its `--install`.
    NeedsInstall {
        detail: String,
    },
    /// Windows: no recorder installed and no `--assistant` payload was given.
    NotInstalled,
    /// macOS: the signed app from its disk image is not installed.
    AppNotInstalled,
    InvalidAssistant(String),
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ToolCheck {
    Ready { detail: String },
    Missing,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PythonCheck {
    Ready { program: String, version: String },
    Missing { detail: String },
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum VenvCheck {
    Ready { detail: String },
    Missing { detail: String, next: String },
    Incomplete { detail: String, next: String },
    Failed { detail: String },
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum AccessCheck {
    Ready { detail: String, notes: Vec<String> },
    Missing { detail: String, next: Vec<String> },
    Unverified { detail: String },
    Failed { detail: String },
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ContainerCheck {
    NotNeeded,
    Ready { detail: String },
    Missing { detail: String, next: String },
    Failed { detail: String },
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ContainerPreparation {
    NotNeeded,
    Ready { detail: String },
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ClaudeCheck {
    NotNeeded,
    Ready { detail: String },
    Missing { detail: String, next: String },
    Failed { detail: String },
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Inspection {
    pub platform: Platform,
    /// Whether the configured existing settings want minutes.
    pub minutes: bool,
    pub busy: bool,
    pub recorder: RecorderCheck,
    pub runner_installed: bool,
    pub runner_detail: String,
    pub watcher_registered: bool,
    pub watcher_running: bool,
    pub ffmpeg: ToolCheck,
    pub ffprobe: ToolCheck,
    pub python: PythonCheck,
    pub venv: VenvCheck,
    pub access: AccessCheck,
    pub claude: ClaudeCheck,
    pub container: ContainerCheck,
    /// Windows: container artifacts exist although no lane is wanted now.
    pub container_leftovers: bool,
    pub custom_venv: bool,
    pub install_command: Option<String>,
}

impl Inspection {
    pub fn for_platform(platform: Platform) -> Self {
        Inspection {
            platform,
            minutes: platform == Platform::Mac,
            busy: false,
            recorder: RecorderCheck::NotInstalled,
            runner_installed: false,
            runner_detail: String::new(),
            watcher_registered: false,
            watcher_running: false,
            ffmpeg: ToolCheck::Missing,
            ffprobe: ToolCheck::Missing,
            python: PythonCheck::Missing {
                detail: "Python 3.12 or later was not found on PATH".into(),
            },
            venv: VenvCheck::Missing {
                detail: "the skill's venv is not ready".into(),
                next: "run setup without --check".into(),
            },
            access: AccessCheck::Unverified {
                detail: "model access was not checked".into(),
            },
            claude: if platform == Platform::Mac {
                ClaudeCheck::Missing {
                    detail: "claude was not found".into(),
                    next: "install Claude Code".into(),
                }
            } else {
                ClaudeCheck::NotNeeded
            },
            container: ContainerCheck::NotNeeded,
            container_leftovers: false,
            custom_venv: false,
            install_command: None,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RunnerInstall {
    Done { detail: String },
    Busy,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct VenvPreparation {
    pub detail: String,
    pub access: AccessCheck,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ArmResult {
    Armed { detail: String },
    Busy,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RecordingsCheck {
    Ready { detail: String },
    Missing { detail: String },
}

/// The operating-system operations setup branches on. Read-only probes and effects are separate;
/// [`inspect`](SetupPort::inspect) must not write anything.
pub trait SetupPort {
    fn inspect(&mut self, assistant: Option<&str>) -> Result<Inspection>;
    fn install_assistant(&mut self, assistant: &str) -> Result<String>;
    fn install_runner(&mut self) -> Result<RunnerInstall>;
    fn prepare_venv(&mut self) -> Result<VenvPreparation>;
    fn check_recordings(&mut self) -> Result<RecordingsCheck>;
    fn prepare_container(&mut self) -> Result<ContainerPreparation> {
        Err(crate::error::Error::new(
            "container preparation is only available on Windows",
        ))
    }
    fn arm_watcher(&mut self) -> Result<ArmResult>;
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ItemState {
    Ready,
    Missing,
    Failed,
}

impl ItemState {
    pub fn label(self) -> &'static str {
        match self {
            ItemState::Ready => "ready",
            ItemState::Missing => "missing",
            ItemState::Failed => "failed",
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Item {
    pub name: String,
    pub state: ItemState,
    pub detail: String,
    pub next: Option<String>,
}

impl Item {
    pub fn ready(name: &str, detail: impl Into<String>) -> Self {
        Item {
            name: name.into(),
            state: ItemState::Ready,
            detail: detail.into(),
            next: None,
        }
    }

    pub fn missing(name: &str, detail: impl Into<String>, next: impl Into<String>) -> Self {
        Item {
            name: name.into(),
            state: ItemState::Missing,
            detail: detail.into(),
            next: Some(next.into()),
        }
    }

    pub fn failed(name: &str, detail: impl Into<String>, next: Option<&str>) -> Self {
        Item {
            name: name.into(),
            state: ItemState::Failed,
            detail: detail.into(),
            next: next.map(String::from),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SetupReport {
    pub items: Vec<Item>,
    /// The macOS install command for the configured mode, printed as the last line.
    pub action: Option<String>,
    pub code: u8,
}

impl SetupReport {
    pub fn render(&self) -> String {
        let mut out = String::new();
        for item in &self.items {
            out.push_str(&format!("{} {}: {}\n", item.state.label(), item.name, item.detail));
            if let Some(next) = &item.next {
                out.push_str(&format!("  next: {next}\n"));
            }
        }
        if let Some(action) = &self.action {
            out.push_str("\nInstall the runner with:\n");
            out.push_str(action);
            out.push('\n');
        }
        out
    }

    pub fn ready(&self) -> bool {
        self.code == 0
    }
}

fn finish(items: Vec<Item>, action: Option<String>) -> SetupReport {
    let code = if items.iter().any(|item| item.state == ItemState::Failed) {
        1
    } else if items.iter().any(|item| item.state == ItemState::Missing) {
        2
    } else {
        0
    };
    SetupReport { items, action, code }
}

fn all_ready(items: &[Item]) -> bool {
    items.iter().all(|item| item.state == ItemState::Ready)
}

fn ffmpeg_next(platform: Platform) -> &'static str {
    match platform {
        Platform::Windows => {
            "install ffmpeg and ffprobe (for example with `winget install Gyan.FFmpeg`), open a new terminal, then run setup again"
        }
        Platform::Mac => "install ffmpeg and ffprobe (for example with `brew install ffmpeg`), then run setup again",
    }
}

fn python_next(platform: Platform) -> &'static str {
    match platform {
        Platform::Windows => {
            "install Python 3.12 or later (for example with `winget install Python.Python.3.12`), open a new terminal, then run setup again"
        }
        Platform::Mac => {
            "install Python 3.12 or later (for example with `brew install python@3.12`), then run setup again"
        }
    }
}

fn combined_access_detail(detail: &str, notes: &[String]) -> String {
    if notes.is_empty() {
        detail.to_string()
    } else {
        format!("{detail}; {}", notes.join("; "))
    }
}

fn push_venv_check(items: &mut Vec<Item>, venv: &VenvCheck) -> bool {
    match venv {
        VenvCheck::Ready { detail } => {
            items.push(Item::ready("venv", detail.clone()));
            true
        }
        VenvCheck::Missing { detail, next } => {
            items.push(Item::missing("venv", detail.clone(), next.clone()));
            false
        }
        VenvCheck::Incomplete { detail, next } => {
            items.push(Item::missing("venv", detail.clone(), next.clone()));
            false
        }
        VenvCheck::Failed { detail } => {
            items.push(Item::failed(
                "venv",
                detail.clone(),
                Some("fix the problem above and run setup again"),
            ));
            false
        }
    }
}

fn push_access_check(items: &mut Vec<Item>, access: &AccessCheck, check_mode: bool) -> bool {
    match access {
        AccessCheck::Ready { detail, notes } => {
            items.push(Item::ready("model access", combined_access_detail(detail, notes)));
            true
        }
        AccessCheck::Missing { detail, next } => {
            items.push(Item::missing("model access", detail.clone(), next.join("; ")));
            false
        }
        AccessCheck::Unverified { detail } => {
            if check_mode {
                items.push(Item::ready("model access", detail.clone()));
                true
            } else {
                items.push(Item::missing(
                    "model access",
                    detail.clone(),
                    "run setup without --check to verify access",
                ));
                false
            }
        }
        AccessCheck::Failed { detail } => {
            items.push(Item::failed(
                "model access",
                detail.clone(),
                Some("fix the problem above and run setup again"),
            ));
            false
        }
    }
}

/// Runs the shared setup flow. Pure decision logic: all effects go through `port`.
pub fn run(mode: SetupMode, assistant: Option<&str>, port: &mut dyn SetupPort) -> Result<SetupReport> {
    let inspection = port.inspect(assistant)?;
    let platform = inspection.platform;
    let action = if platform == Platform::Mac {
        inspection.install_command.clone()
    } else {
        None
    };
    let mut items = Vec::new();
    let mut runner_item_reported = false;
    let mut runner_changed = false;
    let mut venv_ready = false;
    let mut watcher_registered = inspection.watcher_registered;
    let mut watcher_running = inspection.watcher_running;

    if inspection.busy {
        if mode == SetupMode::Apply {
            items.push(Item::failed(
                "runner",
                "a recording is being worked on by another run",
                Some("try again when the runner has finished"),
            ));
            return Ok(finish(items, None));
        }
        items.push(Item::missing(
            "runner",
            "a recording is being worked on by another run",
            "try again when the runner has finished",
        ));
        runner_item_reported = true;
    }

    // 1. The recorder. Windows installs it with its own --install from the package payload; a Mac
    //    checks the app installed from its signed disk image and never installs it.
    match (&inspection.recorder, platform) {
        (RecorderCheck::Ready { detail }, _) => {
            items.push(Item::ready("recorder", detail.clone()));
        }
        (RecorderCheck::NeedsInstall { detail }, Platform::Windows) => {
            if mode == SetupMode::Check {
                items.push(Item::missing(
                    "recorder",
                    detail.clone(),
                    "run setup without --check to install the recorder",
                ));
            } else if let Some(path) = assistant {
                match port.install_assistant(path) {
                    Ok(detail) => {
                        items.push(Item::ready("recorder", detail));
                    }
                    Err(error) => {
                        items.push(Item::failed(
                            "recorder",
                            format!("installing meeting-assistant failed: {error}"),
                            Some("fix the problem above and run setup again"),
                        ));
                        return Ok(finish(items, action));
                    }
                }
            } else {
                items.push(Item::missing(
                    "recorder",
                    detail.clone(),
                    "pass --assistant <path to meeting-assistant.exe> and run setup again",
                ));
            }
        }
        (RecorderCheck::NotInstalled, Platform::Windows) => {
            items.push(Item::missing(
                "recorder",
                "meeting-assistant is not installed",
                "run Setup.cmd from the package, or pass --assistant <path to meeting-assistant.exe>",
            ));
        }
        (RecorderCheck::InvalidAssistant(detail), Platform::Windows) => {
            items.push(Item::failed(
                "recorder",
                detail.clone(),
                Some("pass --assistant <path to meeting-assistant.exe>"),
            ));
            return Ok(finish(items, action));
        }
        (RecorderCheck::AppNotInstalled, Platform::Mac) => {
            items.push(Item::missing(
                "recorder",
                "Meeting Assistant is not installed",
                "open the Meeting Assistant disk image, install the app, then run setup again",
            ));
        }
        (RecorderCheck::InvalidAssistant(detail), Platform::Mac) => {
            items.push(Item::failed(
                "recorder",
                detail.clone(),
                Some("install Meeting Assistant again from its signed disk image"),
            ));
            return Ok(finish(items, action));
        }
        (_, Platform::Mac) => {
            items.push(Item::missing(
                "recorder",
                "Meeting Assistant is not installed",
                "open the Meeting Assistant disk image, install the app, then run setup again",
            ));
        }
        (_, Platform::Windows) => {
            items.push(Item::missing(
                "recorder",
                "meeting-assistant is not installed",
                "pass --assistant <path to meeting-assistant.exe> and run setup again",
            ));
        }
    }

    // 2. The runner itself. Windows installs skill, programs and transcription-only settings without
    //    starting the watcher; a Mac ends with the install command instead.
    if platform == Platform::Windows && !runner_item_reported {
        if inspection.runner_installed {
            let detail = if inspection.runner_detail.is_empty() {
                "installed for transcription only".into()
            } else {
                inspection.runner_detail.clone()
            };
            items.push(Item::ready("runner", detail));
        } else if mode == SetupMode::Check {
            items.push(Item::missing(
                "runner",
                "not installed yet or out of date",
                "run setup without --check to install the runner and its skill for transcription only",
            ));
        } else {
            match port.install_runner() {
                Ok(RunnerInstall::Done { detail }) => {
                    items.push(Item::ready("runner", detail));
                    runner_changed = true;
                    // The runner install runs without autostart, so it ends a running watcher and
                    // removes its logon entry; the watcher must be decided after that effect.
                    watcher_registered = false;
                    watcher_running = false;
                }
                Ok(RunnerInstall::Busy) => {
                    items.push(Item::failed(
                        "runner",
                        "a recording is being worked on by another run",
                        Some("try again when the runner has finished"),
                    ));
                    return Ok(finish(items, action));
                }
                Err(error) => {
                    items.push(Item::failed(
                        "runner",
                        format!("installing the runner failed: {error}"),
                        Some("fix the problem above and run setup again"),
                    ));
                    return Ok(finish(items, action));
                }
            }
        }
    }

    // 3. The folder the runner will watch, resolved the same way the runner resolves it. On
    //    Windows this asks the just-installed recorder; a failure must stop the watcher from arming.
    match port.check_recordings()? {
        RecordingsCheck::Ready { detail } => items.push(Item::ready("recordings", detail)),
        RecordingsCheck::Missing { detail } => items.push(Item::missing(
            "recordings",
            detail,
            format!("fix the recordings folder or recorder, or {RECORDER_HINT}; then run setup again"),
        )),
    }

    // 4. The tools the skill's environment needs.
    let mut tools_ready = true;
    match &inspection.ffmpeg {
        ToolCheck::Ready { detail } => items.push(Item::ready("ffmpeg", detail.clone())),
        ToolCheck::Missing => {
            items.push(Item::missing("ffmpeg", "not found on PATH", ffmpeg_next(platform)));
            tools_ready = false;
        }
    }
    match &inspection.ffprobe {
        ToolCheck::Ready { detail } => items.push(Item::ready("ffprobe", detail.clone())),
        ToolCheck::Missing => {
            items.push(Item::missing("ffprobe", "not found on PATH", ffmpeg_next(platform)));
            tools_ready = false;
        }
    }
    match &inspection.python {
        PythonCheck::Ready { program, version } => items.push(Item::ready("python", format!("{version} at {program}"))),
        PythonCheck::Missing { detail } => {
            items.push(Item::missing("python", detail.clone(), python_next(platform)));
            tools_ready = false;
        }
    }

    // 5. The skill's venv and access to the gated models.
    if !tools_ready {
        items.push(Item::missing(
            "venv",
            "not checked until ffmpeg, ffprobe and Python 3.12 or later are ready",
            "finish the items above, then run setup again",
        ));
        items.push(Item::missing(
            "model access",
            "not checked until ffmpeg, ffprobe and Python 3.12 or later are ready",
            "finish the items above, then run setup again",
        ));
    } else {
        match mode {
            SetupMode::Check => {
                venv_ready = push_venv_check(&mut items, &inspection.venv);
                push_access_check(&mut items, &inspection.access, true);
            }
            SetupMode::Apply => {
                let custom_stale_until_skill = platform == Platform::Windows
                    && runner_changed
                    && matches!(&inspection.venv, VenvCheck::Missing { detail, .. } if detail.contains("the runner's skill is not installed"));
                if inspection.custom_venv
                    && !matches!(inspection.venv, VenvCheck::Ready { .. })
                    && !custom_stale_until_skill
                {
                    venv_ready = push_venv_check(&mut items, &inspection.venv);
                    items.push(Item::missing(
                        "model access",
                        "not checked until the skill's environment is ready",
                        "finish the items above, then run setup again",
                    ));
                } else {
                    // Apply runs the installed skill's setup.py every time the tools are present so that it
                    // reports pip, packages, telemetry and current gated-model access; it installs nothing
                    // the venv already has.
                    match port.prepare_venv() {
                        Ok(preparation) => {
                            venv_ready = true;
                            items.push(Item::ready("venv", preparation.detail));
                            push_access_check(&mut items, &preparation.access, false);
                        }
                        Err(error) => {
                            items.push(Item::failed(
                                "venv",
                                format!("preparing the skill's environment failed: {error}"),
                                Some("fix the problem above and run setup again"),
                            ));
                            items.push(Item::missing(
                                "model access",
                                "not checked until the skill's environment is ready",
                                "finish the items above, then run setup again",
                            ));
                        }
                    }
                }
            }
        }
    }

    // 6. Claude, only when minutes are wanted; never with a real prompt.
    if inspection.minutes {
        match &inspection.claude {
            ClaudeCheck::NotNeeded => {}
            ClaudeCheck::Ready { detail } => items.push(Item::ready("claude", detail.clone())),
            ClaudeCheck::Missing { detail, next } => {
                items.push(Item::missing("claude", detail.clone(), next.clone()));
            }
            ClaudeCheck::Failed { detail } => {
                items.push(Item::failed(
                    "claude",
                    detail.clone(),
                    Some("fix Claude Code and run setup again"),
                ));
            }
        }
    }

    // 7. The Windows container lane, when minutes or a replacement script are wanted.
    if platform == Platform::Windows {
        match mode {
            SetupMode::Check => match &inspection.container {
                ContainerCheck::NotNeeded => {}
                ContainerCheck::Ready { detail } => items.push(Item::ready("container", detail.clone())),
                ContainerCheck::Missing { detail, next } => {
                    items.push(Item::missing("container", detail.clone(), next.clone()));
                }
                ContainerCheck::Failed { detail } => items.push(Item::failed(
                    "container",
                    detail.clone(),
                    Some("fix the problem above and run setup again"),
                )),
            },
            SetupMode::Apply => match &inspection.container {
                ContainerCheck::NotNeeded => {
                    if inspection.container_leftovers {
                        match port.prepare_container() {
                            Ok(ContainerPreparation::NotNeeded | ContainerPreparation::Ready { .. }) => {}
                            Err(error) => items.push(Item::failed(
                                "container",
                                format!("removing the container lane failed: {error}"),
                                Some("fix the problem above and run setup again"),
                            )),
                        }
                    }
                }
                ContainerCheck::Ready { detail } if !runner_changed => {
                    items.push(Item::ready("container", detail.clone()));
                }
                ContainerCheck::Ready { .. } | ContainerCheck::Missing { .. } | ContainerCheck::Failed { .. } => {
                    if !tools_ready || !venv_ready {
                        items.push(Item::missing(
                            "container",
                            "not prepared until ffmpeg, ffprobe, Python 3.12 or later and the skill's venv are ready",
                            "finish the items above, then run setup again",
                        ));
                    } else {
                        match port.prepare_container() {
                            Ok(ContainerPreparation::Ready { detail }) => items.push(Item::ready("container", detail)),
                            Ok(ContainerPreparation::NotNeeded) => {}
                            Err(error) => items.push(Item::failed(
                                "container",
                                format!("preparing the confined runtime failed: {error}"),
                                Some("fix the problem above and run setup again; the transcription-only setup still works"),
                            )),
                        }
                    }
                }
            },
        }
    }

    // 8. The Windows watcher is armed only once everything else is ready. An identical run leaves an
    //    already armed watcher alone.
    if platform == Platform::Windows && !runner_item_reported {
        if watcher_registered && watcher_running {
            items.push(Item::ready("watcher", "running; starts by itself at logon"));
        } else if !all_ready(&items) {
            items.push(Item::missing(
                "watcher",
                "not started while other items are missing",
                "finish the items above, then run setup again",
            ));
        } else if mode == SetupMode::Check {
            let state = match (watcher_registered, watcher_running) {
                (true, false) => "starts at logon but is not running",
                (false, true) => "running but does not start at logon",
                _ => "not armed",
            };
            items.push(Item::missing(
                "watcher",
                state,
                "run setup without --check to arm the watcher",
            ));
        } else {
            match port.arm_watcher() {
                Ok(ArmResult::Armed { detail }) => items.push(Item::ready("watcher", detail)),
                Ok(ArmResult::Busy) => {
                    items.push(Item::failed(
                        "watcher",
                        "a recording is being worked on by another run",
                        Some("try again when the runner has finished"),
                    ));
                }
                Err(error) => {
                    items.push(Item::failed(
                        "watcher",
                        format!("arming the watcher failed: {error}"),
                        Some("fix the problem above and run setup again"),
                    ));
                }
            }
        }
    }

    Ok(finish(items, action))
}

/// Parses the lines `setup.py --check` writes to stderr. Returns the venv and model-access states
/// without turning a probe into an effect.
pub fn parse_setup_check(output: &str, venv_path: &str, custom_venv: bool) -> (VenvCheck, AccessCheck) {
    let mut venv_missing = false;
    let mut venv_present = false;
    let mut pip_ok: Option<bool> = None;
    let mut packages_missing: Option<Vec<String>> = None;
    let mut packages_ok = false;
    let mut probe_failed: Option<String> = None;
    let mut token_present: Option<bool> = None;
    for line in output.lines() {
        let line = line.trim();
        let Some(rest) = line.strip_prefix("[setup] check: ") else {
            continue;
        };
        if rest.starts_with("venv missing:") {
            venv_missing = true;
        } else if rest.starts_with("venv present:") {
            venv_present = true;
        } else if rest == "pip ok" {
            pip_ok = Some(true);
        } else if rest == "pip missing" {
            pip_ok = Some(false);
        } else if let Some(list) = rest.strip_prefix("packages missing: ") {
            packages_missing = Some(list.split(", ").map(String::from).collect());
        } else if rest == "packages ok" {
            packages_ok = true;
        } else if let Some(error) = rest.strip_prefix("packages probe failed: ") {
            probe_failed = Some(error.to_string());
        } else if rest == "token present" {
            token_present = Some(true);
        } else if rest == "token missing" {
            token_present = Some(false);
        }
    }
    let repair = if custom_venv {
        format!(
            "repair the configured venv at {venv_path} with Python 3.12 or later and the packages listed in the skill's scripts/setup.py; setup does not replace it"
        )
    } else {
        "run setup without --check to create or repair it".to_string()
    };
    let venv = if venv_missing || (!venv_present && pip_ok.is_none() && !packages_ok) {
        VenvCheck::Missing {
            detail: format!("the skill's venv is missing at {venv_path}"),
            next: repair,
        }
    } else if pip_ok == Some(false) {
        VenvCheck::Incomplete {
            detail: format!("pip is missing from the venv at {venv_path}"),
            next: repair,
        }
    } else if let Some(error) = probe_failed {
        VenvCheck::Failed {
            detail: format!("checking the Python packages failed: {error}"),
        }
    } else if let Some(missing) = packages_missing {
        VenvCheck::Incomplete {
            detail: format!("missing Python packages: {}", missing.join(", ")),
            next: repair,
        }
    } else if packages_ok {
        VenvCheck::Ready {
            detail: format!("ready at {venv_path}"),
        }
    } else if venv_present {
        VenvCheck::Incomplete {
            detail: format!("the venv at {venv_path} was not ready"),
            next: repair,
        }
    } else {
        VenvCheck::Missing {
            detail: format!("the skill's venv is missing at {venv_path}"),
            next: repair,
        }
    };
    let access = match token_present {
        Some(true) => AccessCheck::Unverified {
            detail: "a Hugging Face token is present; model access is not checked by --check (run setup without --check to check it)".into(),
        },
        Some(false) => AccessCheck::Missing {
            detail: "no Hugging Face token was found for this user".into(),
            next: login_steps(venv_path),
        },
        None => AccessCheck::Unverified {
            detail: "model access was not checked".into(),
        },
    };
    (venv, access)
}

/// The venv-local `hf` executable used for `hf auth login`.
pub fn hf_command(venv_python: &str) -> String {
    let name = if cfg!(windows) { "hf.exe" } else { "hf" };
    Path::new(venv_python)
        .parent()
        .map(|folder| folder.join(name))
        .unwrap_or_else(|| Path::new(name).to_path_buf())
        .to_string_lossy()
        .into_owned()
}

fn login_steps(venv_python: &str) -> Vec<String> {
    vec![
        format!(
            "accept the terms at https://huggingface.co/{COHERE_MODEL} and https://huggingface.co/{PYANNOTE_MODEL} with your own account"
        ),
        format!("run `{} auth login` once", hf_command(venv_python)),
    ]
}

/// Parses the model access report lines that `setup.py` writes to stderr.
pub fn parse_model_access(output: &str) -> AccessCheck {
    let mut accessible: Vec<String> = Vec::new();
    let mut denied: Vec<(String, String)> = Vec::new();
    for line in output.lines() {
        let line = line.trim();
        if let Some(repo) = line.strip_prefix("[setup] access ok: ") {
            accessible.push(repo.trim().to_string());
        } else if let Some(rest) = line.strip_prefix("[setup] NO ACCESS: ") {
            let repo = rest.split_whitespace().next().unwrap_or("").to_string();
            denied.push((repo, rest.to_string()));
        }
    }
    let required = [COHERE_MODEL, PYANNOTE_MODEL];
    let missing: Vec<&(String, String)> = denied
        .iter()
        .filter(|(repo, _)| required.contains(&repo.as_str()))
        .collect();
    if !missing.is_empty() || required.iter().any(|repo| !accessible.iter().any(|ok| ok == repo)) {
        let mut next: Vec<String> = denied.iter().map(|(_, line)| line.clone()).collect();
        if next.is_empty() {
            next.extend(login_steps(""));
        }
        next.push("then run setup again".into());
        return AccessCheck::Missing {
            detail: format!(
                "the gated models ({COHERE_MODEL} and {PYANNOTE_MODEL}) are not accessible with this Hugging Face account"
            ),
            next,
        };
    }
    let mut notes = Vec::new();
    for (repo, line) in &denied {
        if repo != COHERE_MODEL && repo != PYANNOTE_MODEL {
            notes.push(format!("optional diarizer check: {line}"));
        }
    }
    AccessCheck::Ready {
        detail: format!("the gated Cohere and pyannote models are accessible ({COHERE_MODEL}, {PYANNOTE_MODEL})"),
        notes,
    }
}

/// SHA-256 of bytes as lowercase hexadecimal, used to identify a recorder payload receipt.
pub fn sha256_hex(input: &[u8]) -> String {
    crate::sha256::sha256_hex(input)
}

#[cfg(test)]
mod tests {
    use super::*;

    struct FakePort {
        inspection: Inspection,
        calls: Vec<String>,
        fail_assistant: Option<String>,
        runner_busy: bool,
        arm_busy: bool,
        preparations: Vec<VenvPreparation>,
        recordings: RecordingsCheck,
        recorder_installs: usize,
        runner_installs: usize,
        prepare_calls: usize,
        recordings_calls: usize,
        arm_calls: usize,
    }

    impl FakePort {
        fn new(inspection: Inspection) -> FakePort {
            FakePort {
                inspection,
                calls: Vec::new(),
                fail_assistant: None,
                runner_busy: false,
                arm_busy: false,
                preparations: Vec::new(),
                recordings: RecordingsCheck::Ready {
                    detail: "/recordings".into(),
                },
                recorder_installs: 0,
                runner_installs: 0,
                prepare_calls: 0,
                recordings_calls: 0,
                arm_calls: 0,
            }
        }
    }

    impl SetupPort for FakePort {
        fn inspect(&mut self, _assistant: Option<&str>) -> Result<Inspection> {
            self.calls.push("inspect".into());
            Ok(self.inspection.clone())
        }

        fn install_assistant(&mut self, _assistant: &str) -> Result<String> {
            self.calls.push("install_assistant".into());
            self.recorder_installs += 1;
            if let Some(error) = &self.fail_assistant {
                return Err(crate::error::Error::new(error.clone()));
            }
            self.inspection.recorder = RecorderCheck::Ready {
                detail: "installed meeting-assistant".into(),
            };
            Ok("installed meeting-assistant".into())
        }

        fn install_runner(&mut self) -> Result<RunnerInstall> {
            self.calls.push("install_runner".into());
            if self.runner_busy {
                return Ok(RunnerInstall::Busy);
            }
            self.runner_installs += 1;
            self.inspection.runner_installed = true;
            self.inspection.runner_detail = "installed for transcription only".into();
            // The real runner install runs with autostart=false, which ends a running watcher and
            // removes its logon entry.
            self.inspection.watcher_registered = false;
            self.inspection.watcher_running = false;
            Ok(RunnerInstall::Done {
                detail: "installed for transcription only".into(),
            })
        }

        fn prepare_venv(&mut self) -> Result<VenvPreparation> {
            self.calls.push("prepare_venv".into());
            self.prepare_calls += 1;
            let preparation = self.preparations.remove(0);
            self.inspection.venv = VenvCheck::Ready {
                detail: preparation.detail.clone(),
            };
            self.inspection.access = preparation.access.clone();
            Ok(preparation)
        }

        fn check_recordings(&mut self) -> Result<RecordingsCheck> {
            self.calls.push("check_recordings".into());
            self.recordings_calls += 1;
            Ok(self.recordings.clone())
        }

        fn prepare_container(&mut self) -> Result<ContainerPreparation> {
            self.calls.push("prepare_container".into());
            if let ContainerCheck::Missing { .. } = self.inspection.container {
                self.inspection.container = ContainerCheck::Ready {
                    detail: "the container lane is ready".into(),
                };
            }
            Ok(ContainerPreparation::Ready {
                detail: "the container lane is ready".into(),
            })
        }

        fn arm_watcher(&mut self) -> Result<ArmResult> {
            self.calls.push("arm_watcher".into());
            self.arm_calls += 1;
            if self.arm_busy {
                return Ok(ArmResult::Busy);
            }
            self.inspection.watcher_registered = true;
            self.inspection.watcher_running = true;
            Ok(ArmResult::Armed {
                detail: "running; starts by itself at logon".into(),
            })
        }
    }

    fn ready_access() -> AccessCheck {
        AccessCheck::Ready {
            detail: "the gated models are accessible".into(),
            notes: Vec::new(),
        }
    }

    fn ready_venv() -> VenvCheck {
        VenvCheck::Ready {
            detail: "ready at /venv/python".into(),
        }
    }

    fn ready_tools(inspection: &mut Inspection) {
        inspection.ffmpeg = ToolCheck::Ready {
            detail: "/bin/ffmpeg".into(),
        };
        inspection.ffprobe = ToolCheck::Ready {
            detail: "/bin/ffprobe".into(),
        };
        inspection.python = PythonCheck::Ready {
            program: "/bin/python3".into(),
            version: "Python 3.12.4".into(),
        };
    }

    fn windows_needs_setup() -> Inspection {
        let mut inspection = Inspection::for_platform(Platform::Windows);
        inspection.recorder = RecorderCheck::NeedsInstall {
            detail: "the installed copy differs".into(),
        };
        inspection.runner_installed = false;
        ready_tools(&mut inspection);
        inspection.venv = VenvCheck::Missing {
            detail: "venv missing".into(),
            next: "run setup without --check".into(),
        };
        inspection.access = AccessCheck::Unverified {
            detail: "not checked".into(),
        };
        inspection
    }

    fn windows_ready() -> Inspection {
        let mut inspection = Inspection::for_platform(Platform::Windows);
        inspection.recorder = RecorderCheck::Ready {
            detail: "installed at C:/MeetingAssistant/meeting-assistant.exe".into(),
        };
        inspection.runner_installed = true;
        inspection.runner_detail = "installed for transcription only".into();
        inspection.watcher_registered = true;
        inspection.watcher_running = true;
        ready_tools(&mut inspection);
        inspection.venv = ready_venv();
        inspection.access = ready_access();
        inspection
    }

    fn mac_ready(minutes: bool) -> Inspection {
        let mut inspection = Inspection::for_platform(Platform::Mac);
        inspection.minutes = minutes;
        inspection.recorder = RecorderCheck::Ready {
            detail: "installed at /Applications/Meeting Assistant.app".into(),
        };
        ready_tools(&mut inspection);
        inspection.venv = ready_venv();
        inspection.access = ready_access();
        inspection.claude = if minutes {
            ClaudeCheck::Ready {
                detail: "found at /usr/local/bin/claude; login status unverified".into(),
            }
        } else {
            ClaudeCheck::NotNeeded
        };
        inspection.install_command = Some(if minutes {
            "meeting-minutes-runner install --self-name \"Ada\"".into()
        } else {
            "meeting-minutes-runner install --transcription-only".into()
        });
        inspection
    }

    fn effect_calls(calls: &[String]) -> Vec<&str> {
        calls
            .iter()
            .filter(|call| !matches!(call.as_str(), "inspect" | "check_recordings"))
            .map(String::as_str)
            .collect()
    }

    #[test]
    fn apply_runs_the_effects_in_order_and_arms_the_watcher_last() {
        let mut port = FakePort::new(windows_needs_setup());
        port.preparations.push(VenvPreparation {
            detail: "ready at C:/venv/python.exe".into(),
            access: ready_access(),
        });
        let report = run(SetupMode::Apply, Some("C:/pkg/meeting-assistant.exe"), &mut port).unwrap();
        assert_eq!(report.code, 0, "{}", report.render());
        assert_eq!(
            effect_calls(&port.calls),
            ["install_assistant", "install_runner", "prepare_venv", "arm_watcher"]
        );
        assert!(report.ready());
        assert!(
            report
                .items
                .iter()
                .any(|item| item.name == "watcher" && item.state == ItemState::Ready)
        );
        assert!(report.action.is_none());
    }

    #[test]
    fn check_mode_reports_without_calling_any_effect() {
        let mut port = FakePort::new(windows_needs_setup());
        let report = run(SetupMode::Check, Some("C:/pkg/meeting-assistant.exe"), &mut port).unwrap();
        assert_eq!(report.code, 2, "{}", report.render());
        assert!(effect_calls(&port.calls).is_empty(), "{:?}", port.calls);
        assert!(
            report
                .items
                .iter()
                .any(|item| item.name == "recorder" && item.state == ItemState::Missing)
        );
        assert!(
            report
                .items
                .iter()
                .any(|item| item.name == "ffmpeg" && item.state == ItemState::Ready)
        );
        let missing_watcher = report
            .items
            .iter()
            .find(|item| item.name == "watcher")
            .expect("watcher item");
        assert_eq!(missing_watcher.state, ItemState::Missing);
    }

    #[test]
    fn a_busy_runner_is_left_alone_and_asked_to_try_later() {
        let mut inspection = windows_needs_setup();
        inspection.busy = true;
        let mut port = FakePort::new(inspection);
        let report = run(SetupMode::Apply, Some("C:/pkg/meeting-assistant.exe"), &mut port).unwrap();
        assert_eq!(report.code, 1, "{}", report.render());
        assert!(effect_calls(&port.calls).is_empty(), "{:?}", port.calls);
        let runner = report.items.iter().find(|item| item.name == "runner").unwrap();
        assert_eq!(runner.state, ItemState::Failed);
        assert!(runner.next.as_deref().unwrap_or("").contains("try again"));
    }

    #[test]
    fn a_missing_tool_stops_before_venv_and_watcher_and_says_what_to_install() {
        let mut inspection = windows_needs_setup();
        inspection.ffmpeg = ToolCheck::Missing;
        let mut port = FakePort::new(inspection);
        let report = run(SetupMode::Apply, Some("C:/pkg/meeting-assistant.exe"), &mut port).unwrap();
        assert_eq!(report.code, 2, "{}", report.render());
        assert_eq!(
            effect_calls(&port.calls),
            ["install_assistant", "install_runner"],
            "unexpected effects: {:?}",
            port.calls
        );
        let ffmpeg = report.items.iter().find(|item| item.name == "ffmpeg").unwrap();
        assert_eq!(ffmpeg.state, ItemState::Missing);
        assert!(
            ffmpeg
                .next
                .as_deref()
                .unwrap_or("")
                .contains("winget install Gyan.FFmpeg")
        );
        let runner = report.items.iter().find(|item| item.name == "runner").unwrap();
        assert_eq!(runner.state, ItemState::Ready);
        let watcher = report.items.iter().find(|item| item.name == "watcher").unwrap();
        assert_eq!(watcher.state, ItemState::Missing);
    }

    #[test]
    fn a_failed_recorder_install_stops_before_installing_the_runner() {
        let mut port = FakePort::new(windows_needs_setup());
        port.fail_assistant = Some("exit code 7".into());
        let report = run(SetupMode::Apply, Some("C:/pkg/meeting-assistant.exe"), &mut port).unwrap();
        assert_eq!(report.code, 1, "{}", report.render());
        assert_eq!(effect_calls(&port.calls), ["install_assistant"]);
        let recorder = report.items.iter().find(|item| item.name == "recorder").unwrap();
        assert_eq!(recorder.state, ItemState::Failed);
        assert!(recorder.detail.contains("exit code 7"), "{}", recorder.detail);
    }

    #[test]
    fn a_second_run_resumes_where_it_stopped_without_reinstalling_ready_items() {
        let mut inspection = windows_needs_setup();
        ready_tools(&mut inspection);
        let mut port = FakePort::new(inspection);
        port.preparations.push(VenvPreparation {
            detail: "ready at C:/venv/python.exe".into(),
            access: AccessCheck::Missing {
                detail: "the gated models are not accessible".into(),
                next: vec!["accept the terms and run hf auth login".into()],
            },
        });
        port.preparations.push(VenvPreparation {
            detail: "ready at C:/venv/python.exe".into(),
            access: ready_access(),
        });

        let first = run(SetupMode::Apply, Some("C:/pkg/meeting-assistant.exe"), &mut port).unwrap();
        assert_eq!(first.code, 2, "{}", first.render());
        assert_eq!(
            effect_calls(&port.calls),
            ["install_assistant", "install_runner", "prepare_venv"]
        );
        let access = first.items.iter().find(|item| item.name == "model access").unwrap();
        assert_eq!(access.state, ItemState::Missing);
        assert!(access.next.as_deref().unwrap_or("").contains("hf auth login"));

        port.calls.clear();
        let second = run(SetupMode::Apply, Some("C:/pkg/meeting-assistant.exe"), &mut port).unwrap();
        assert_eq!(second.code, 0, "{}", second.render());
        assert_eq!(effect_calls(&port.calls), ["prepare_venv", "arm_watcher"]);
        assert_eq!(port.recorder_installs, 1);
        assert_eq!(port.runner_installs, 1);
        assert_eq!(port.prepare_calls, 2);
        assert_eq!(port.arm_calls, 1);
    }

    #[test]
    fn reinstalling_the_runner_arms_the_watcher_again() {
        let mut inspection = windows_ready();
        inspection.runner_installed = false;
        let mut port = FakePort::new(inspection);
        port.preparations.push(VenvPreparation {
            detail: "ready at /venv/python".into(),
            access: ready_access(),
        });
        let report = run(SetupMode::Apply, None, &mut port).unwrap();
        assert_eq!(report.code, 0, "{}", report.render());
        assert_eq!(
            effect_calls(&port.calls),
            ["install_runner", "prepare_venv", "arm_watcher"],
            "{:?}",
            port.calls
        );
        assert_eq!(port.arm_calls, 1);
        let watcher = report.items.iter().find(|item| item.name == "watcher").unwrap();
        assert_eq!(watcher.state, ItemState::Ready);
    }

    #[test]
    fn missing_recordings_prevents_arming_and_gives_the_runner_hint() {
        let mut inspection = windows_ready();
        inspection.watcher_registered = false;
        inspection.watcher_running = false;
        let mut port = FakePort::new(inspection);
        port.recordings = RecordingsCheck::Missing {
            detail: "meeting-assistant --show-paths exited with 3".into(),
        };
        port.preparations.push(VenvPreparation {
            detail: "ready at /venv/python".into(),
            access: ready_access(),
        });
        let report = run(SetupMode::Apply, None, &mut port).unwrap();
        assert_eq!(report.code, 2, "{}", report.render());
        assert_eq!(port.recordings_calls, 1);
        assert_eq!(effect_calls(&port.calls), ["prepare_venv"], "{:?}", port.calls);
        assert_eq!(port.arm_calls, 0);
        let recordings = report.items.iter().find(|item| item.name == "recordings").unwrap();
        assert_eq!(recordings.state, ItemState::Missing);
        assert!(
            recordings
                .next
                .as_deref()
                .unwrap_or("")
                .contains("set \"recordings\" in the settings, or \"meeting_assistant\" for a recorder elsewhere"),
            "{}",
            recordings.next.as_deref().unwrap_or("")
        );
        let watcher = report.items.iter().find(|item| item.name == "watcher").unwrap();
        assert_eq!(watcher.state, ItemState::Missing);
    }

    #[test]
    fn an_already_ready_windows_system_reruns_only_setup_py() {
        let mut port = FakePort::new(windows_ready());
        port.preparations.push(VenvPreparation {
            detail: "ready at /venv/python".into(),
            access: ready_access(),
        });
        let report = run(SetupMode::Apply, None, &mut port).unwrap();
        assert_eq!(report.code, 0, "{}", report.render());
        assert_eq!(effect_calls(&port.calls), ["prepare_venv"]);
        assert_eq!(port.prepare_calls, 1);
        assert_eq!(port.recorder_installs, 0);
        assert_eq!(port.runner_installs, 0);
        assert_eq!(port.arm_calls, 0);
        assert!(report.items.iter().all(|item| item.state == ItemState::Ready));
    }

    #[test]
    fn check_mode_on_an_already_ready_system_is_ready_and_changes_nothing() {
        let mut port = FakePort::new(windows_ready());
        let report = run(SetupMode::Check, None, &mut port).unwrap();
        assert_eq!(report.code, 0, "{}", report.render());
        assert!(effect_calls(&port.calls).is_empty());
    }

    #[test]
    fn check_mode_reports_unarmed_watcher_as_missing() {
        let mut inspection = windows_ready();
        inspection.watcher_registered = false;
        inspection.watcher_running = false;
        let mut port = FakePort::new(inspection);
        let report = run(SetupMode::Check, None, &mut port).unwrap();
        assert_eq!(report.code, 2, "{}", report.render());
        assert!(effect_calls(&port.calls).is_empty());
        let watcher = report.items.iter().find(|item| item.name == "watcher").unwrap();
        assert_eq!(watcher.state, ItemState::Missing);
        assert!(watcher.next.as_deref().unwrap_or("").contains("arm the watcher"));
    }

    #[test]
    fn check_mode_reports_model_access_unverified_as_ready_with_a_note() {
        let mut inspection = windows_ready();
        inspection.venv = VenvCheck::Ready {
            detail: "ready at /venv/python".into(),
        };
        inspection.access = AccessCheck::Unverified {
            detail: "a Hugging Face token is present; model access is not checked by --check".into(),
        };
        let mut port = FakePort::new(inspection);
        let report = run(SetupMode::Check, None, &mut port).unwrap();
        assert_eq!(report.code, 0, "{}", report.render());
        let access = report.items.iter().find(|item| item.name == "model access").unwrap();
        assert_eq!(access.state, ItemState::Ready);
        assert!(access.detail.contains("not checked by --check"));
    }

    #[test]
    fn a_mac_apply_stops_when_the_runner_is_busy() {
        let mut inspection = mac_ready(true);
        inspection.busy = true;
        let mut port = FakePort::new(inspection);
        port.preparations.push(VenvPreparation {
            detail: "ready at /venv/python".into(),
            access: ready_access(),
        });
        let report = run(SetupMode::Apply, None, &mut port).unwrap();
        assert_eq!(report.code, 1, "{}", report.render());
        assert!(effect_calls(&port.calls).is_empty(), "{:?}", port.calls);
        assert_eq!(port.prepare_calls, 0);
        let runner = report.items.iter().find(|item| item.name == "runner").unwrap();
        assert_eq!(runner.state, ItemState::Failed);
        assert!(runner.next.as_deref().unwrap_or("").contains("try again"));
        assert!(report.action.is_none());
    }

    #[test]
    fn a_mac_checks_and_ends_with_the_install_command() {
        let mut port = FakePort::new(mac_ready(true));
        port.preparations.push(VenvPreparation {
            detail: "ready at /venv/python".into(),
            access: ready_access(),
        });
        let report = run(SetupMode::Apply, None, &mut port).unwrap();
        assert_eq!(report.code, 0, "{}", report.render());
        assert_eq!(effect_calls(&port.calls), ["prepare_venv"], "{:?}", port.calls);
        assert_eq!(
            report.action.as_deref(),
            Some("meeting-minutes-runner install --self-name \"Ada\"")
        );
        assert!(
            report
                .render()
                .ends_with("meeting-minutes-runner install --self-name \"Ada\"\n")
        );
        assert!(
            report
                .items
                .iter()
                .any(|item| item.name == "claude" && item.state == ItemState::Ready)
        );
    }

    #[test]
    fn a_mac_transcription_only_setup_skips_claude_and_ends_with_that_command() {
        let mut port = FakePort::new(mac_ready(false));
        port.preparations.push(VenvPreparation {
            detail: "ready at /venv/python".into(),
            access: ready_access(),
        });
        let report = run(SetupMode::Apply, None, &mut port).unwrap();
        assert_eq!(report.code, 0, "{}", report.render());
        assert_eq!(effect_calls(&port.calls), ["prepare_venv"]);
        assert!(report.items.iter().all(|item| item.name != "claude"));
        assert_eq!(
            report.action.as_deref(),
            Some("meeting-minutes-runner install --transcription-only")
        );
    }

    #[test]
    fn a_mac_missing_claude_waits_for_the_person_only_when_minutes_are_wanted() {
        let mut inspection = mac_ready(true);
        inspection.claude = ClaudeCheck::Missing {
            detail: "claude was not found".into(),
            next: "install Claude Code".into(),
        };
        let mut port = FakePort::new(inspection);
        port.preparations.push(VenvPreparation {
            detail: "ready at /venv/python".into(),
            access: ready_access(),
        });
        let report = run(SetupMode::Apply, None, &mut port).unwrap();
        assert_eq!(report.code, 2, "{}", report.render());
        assert_eq!(effect_calls(&port.calls), ["prepare_venv"]);
        assert!(
            report
                .items
                .iter()
                .any(|item| item.name == "claude" && item.state == ItemState::Missing)
        );
    }

    #[test]
    fn check_mode_parses_the_setup_script_lines() {
        let output = "\
[setup] check: ffmpeg missing: ffmpeg, ffprobe
[setup] check: venv present: /home/a/.cache/meeting-report/venv/bin/python
[setup] check: pip missing
[setup] check: token missing
";
        let (venv, access) = parse_setup_check(output, "/home/a/.cache/meeting-report/venv/bin/python", false);
        assert!(matches!(venv, VenvCheck::Incomplete { .. }), "{venv:?}");
        assert!(matches!(access, AccessCheck::Missing { .. }), "{access:?}");
        let (venv, access) = parse_setup_check(
            "[setup] check: venv present: /v/python\n[setup] check: pip ok\n[setup] check: packages ok\n[setup] check: token present\n",
            "/v/python",
            false,
        );
        assert!(matches!(venv, VenvCheck::Ready { .. }));
        assert!(matches!(access, AccessCheck::Unverified { .. }));
        let (venv, _) = parse_setup_check(
            "[setup] check: venv present: /custom/python\n[setup] check: pip ok\n[setup] check: packages missing: torch, numpy\n[setup] check: token present\n",
            "/custom/python",
            true,
        );
        match venv {
            VenvCheck::Incomplete { next, .. } => assert!(next.contains("does not replace it"), "{next}"),
            other => panic!("unexpected venv state {other:?}"),
        }
    }

    #[test]
    fn model_access_requires_the_gated_models_and_keeps_nemotron_diagnostics() {
        let ready = "\
[setup] access ok: CohereLabs/cohere-transcribe-03-2026
[setup] access ok: pyannote/speaker-diarization-community-1
[setup] NO ACCESS: nvidia/Nemotron-3-Diarization (LocalTokenNotFoundError: no Hugging Face token). Accept the terms at https://huggingface.co/nvidia/Nemotron-3-Diarization and run: /v/hf auth login
";
        match parse_model_access(ready) {
            AccessCheck::Ready { notes, .. } => {
                assert_eq!(notes.len(), 1);
                assert!(notes[0].contains("Nemotron"));
            }
            other => panic!("expected ready, got {other:?}"),
        }
        let gated = "\
[setup] NO ACCESS: CohereLabs/cohere-transcribe-03-2026 (GatedRepoError: access not granted). Accept the terms at https://huggingface.co/CohereLabs/cohere-transcribe-03-2026 and run: /v/hf auth login
[setup] access ok: pyannote/speaker-diarization-community-1
[setup] access ok: nvidia/Nemotron-3-Diarization
";
        match parse_model_access(gated) {
            AccessCheck::Missing { next, .. } => {
                assert!(
                    next.iter()
                        .any(|line| line.contains("CohereLabs/cohere-transcribe-03-2026"))
                );
                assert!(next.iter().any(|line| line.contains("/v/hf auth login")));
            }
            other => panic!("expected missing, got {other:?}"),
        }
    }

    #[test]
    fn sha256_matches_known_vectors() {
        assert_eq!(
            sha256_hex(b""),
            "e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855"
        );
        assert_eq!(
            sha256_hex(b"abc"),
            "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad"
        );
        assert_eq!(
            sha256_hex(b"The quick brown fox jumps over the lazy dog"),
            "d7a8fbb307d7809469ca9abcb0082e4f8d5651e46d3cdb762d02d0bf37c9e592"
        );
    }

    #[test]
    fn the_hf_login_command_is_local_to_the_venv() {
        let command = hf_command(if cfg!(windows) {
            "C:\\Users\\A\\.cache\\meeting-report\\venv\\Scripts\\python.exe"
        } else {
            "/home/a/.cache/meeting-report/venv/bin/python"
        });
        assert!(
            command.ends_with(if cfg!(windows) { "hf.exe" } else { "hf" }),
            "{command}"
        );
    }
}
