//! Commands: run (what the LaunchAgent starts on a Mac), run-one, status, install and uninstall.

use std::fs;
use std::path::Path;

use crate::config::{Config, ProcessingConfig, config_path, home, resolve_recordings};
use crate::decide::report_name;
use crate::error::{Context, Error, Result};
use crate::files::basename;
use crate::log;
use crate::platform;
use crate::protocol::{RECORDINGS, RelativePath};
use crate::runner::{NamedRun, Outcome, ReportStatus, Rules, Runner, System, report_status};
use crate::setup::{SetupMode, run as run_setup};
#[cfg(not(windows))]
use crate::skill;
use crate::stages::join;
use crate::state::{Completion, Entries, Entry, Status};
use crate::system::HostSystem;
use crate::time::LocalTime;

#[cfg(not(windows))]
pub const USAGE: &str = "usage: meeting-minutes-runner <command> [options]

commands:
  run [-v] [--config <file>]             process what waits (the LaunchAgent starts this on a Mac)
  run-one <recording> [--redo] [--config <file>]
                                         process one recording now, whatever its start, app or length;
                                         --redo makes finished minutes again
  status [--config <file>]               show what the runner knows about each recording
  install [--transcription-only] [--no-autostart] [--self-name <name>] [--recordings <folder>] [--apps <a,b>]
          [--since <time>] [--claude <file>] [--venv-python <file>]
                                         install this program and its meeting-report skill, write the settings
                                         once and load the agent on a Mac; on Windows it installs for
                                         transcription only and the watcher; --no-autostart (Windows only)
                                         installs without the logon entry or the watcher
  setup [--check] [--assistant <path to meeting-assistant.exe>]
                                         check what the recorder and the runner need, report what only you
                                         can do, and install what is ready; on a Mac it prints the install
                                         command instead of installing the app
  uninstall                              unload the agent and remove the program and the skill;
                                         settings, state and logs stay

--config uses another settings file, for trying the runner on a copy of the recordings.";

#[cfg(windows)]
pub const USAGE: &str = "usage: meeting-minutes-runner <command> [options]

commands:
  run [-v] [--config <file>]             process what waits (the LaunchAgent starts this on a Mac)
  run-one <recording> [--redo] [--config <file>]
                                         process one recording now, whatever its start, app or length;
                                         --redo makes finished minutes again
  status [--config <file>]               show what the runner knows about each recording
  install [--transcription-only] [--no-autostart] [--self-name <name>] [--recordings <folder>] [--apps <a,b>]
          [--since <time>] [--claude <file>] [--venv-python <file>]
                                         install this program and its meeting-report skill, write the settings
                                         once and load the agent on a Mac; on Windows it installs the programs,
                                         skill, settings and watcher, transcription-only unless --self-name opts
                                         in to minutes; --no-autostart (Windows only) installs without the logon
                                         entry or the watcher
  setup [--check] [--assistant <path to meeting-assistant.exe>]
                                         check what the recorder and the runner need, report what only you
                                         can do, and install what is ready; on a Mac it prints the install
                                         command instead of installing the app
  uninstall                              stop the watcher and remove its logon entry, both programs and the skill;
                                         on Windows also the AppContainer profile, runtime copies, grants and
                                         self-check record; settings, state, logs and transcripts stay

--config uses another settings file, for trying the runner on a copy of the recordings.";

#[derive(Debug, Default, PartialEq)]
pub struct InstallArgs {
    pub transcription_only: bool,
    pub no_autostart: bool,
    pub self_name: Option<String>,
    pub recordings: Option<String>,
    pub apps: Option<String>,
    pub since: Option<String>,
    pub claude: Option<String>,
    pub venv_python: Option<String>,
}

#[derive(Debug, PartialEq)]
pub enum Command {
    Run {
        verbose: bool,
        config: Option<String>,
    },
    RunOne {
        recording: String,
        config: Option<String>,
        redo: bool,
    },
    Status {
        config: Option<String>,
    },
    Install(InstallArgs),
    Setup {
        check: bool,
        assistant: Option<String>,
    },
    Uninstall,
    Help,
}

pub fn main(args: &[String]) -> u8 {
    match parse(args) {
        Ok(command) => execute(command),
        Err(message) => {
            eprintln!("{message}\n\n{USAGE}");
            2
        }
    }
}

struct Options(Vec<String>);

impl Options {
    fn flag(&mut self, names: &[&str]) -> bool {
        let found = self.0.iter().position(|arg| names.contains(&arg.as_str()));
        found.map(|at| self.0.remove(at)).is_some()
    }

    fn value(&mut self, name: &str) -> std::result::Result<Option<String>, String> {
        if let Some(at) = self.0.iter().position(|arg| arg == name) {
            if at + 1 >= self.0.len() {
                return Err(format!("{name} needs a value"));
            }
            let value = self.0.remove(at + 1);
            self.0.remove(at);
            return Ok(Some(value));
        }
        let prefix = format!("{name}=");
        let found = self.0.iter().position(|arg| arg.starts_with(&prefix));
        Ok(found.map(|at| self.0.remove(at)[prefix.len()..].to_string()))
    }

    fn positional(&mut self, what: &str) -> std::result::Result<String, String> {
        match self.0.iter().position(|arg| !arg.starts_with('-')) {
            Some(at) => Ok(self.0.remove(at)),
            None => Err(format!("{what} is needed")),
        }
    }

    fn finish(self) -> std::result::Result<(), String> {
        if self.0.is_empty() {
            Ok(())
        } else {
            Err(format!("unexpected {}", self.0.join(" ")))
        }
    }
}

pub fn parse(args: &[String]) -> std::result::Result<Command, String> {
    let Some((command, rest)) = args.split_first() else {
        return Err("a command is needed".into());
    };
    let mut options = Options(rest.to_vec());
    let parsed = match command.as_str() {
        "run" => Command::Run {
            verbose: options.flag(&["-v", "--verbose"]),
            config: options.value("--config")?,
        },
        "run-one" => {
            let config = options.value("--config")?;
            let redo = options.flag(&["--redo"]);
            Command::RunOne {
                recording: options.positional("the recording's file name")?,
                config,
                redo,
            }
        }
        "status" => Command::Status {
            config: options.value("--config")?,
        },
        "install" => Command::Install(InstallArgs {
            transcription_only: options.flag(&["--transcription-only"]),
            no_autostart: options.flag(&["--no-autostart"]),
            self_name: options.value("--self-name")?,
            recordings: options.value("--recordings")?,
            apps: options.value("--apps")?,
            since: options.value("--since")?,
            claude: options.value("--claude")?,
            venv_python: options.value("--venv-python")?,
        }),
        "setup" => Command::Setup {
            check: options.flag(&["--check"]),
            assistant: options.value("--assistant")?,
        },
        "uninstall" => Command::Uninstall,
        "help" | "-h" | "--help" => Command::Help,
        other => return Err(format!("unknown command {other}")),
    };
    options.finish()?;
    Ok(parsed)
}

fn execute(command: Command) -> u8 {
    let result = match command {
        Command::Help => {
            println!("{USAGE}");
            Ok(0)
        }
        Command::Install(args) => install(&args),
        Command::Setup { check, assistant } => setup_command(check, assistant),
        Command::Uninstall => uninstall(),
        Command::Status { config } => status(config),
        Command::Run { verbose, config } => load_run(config, None, verbose),
        Command::RunOne {
            recording,
            config,
            redo,
        } => load_run(
            config,
            Some(NamedRun {
                name: basename(&recording),
                redo,
            }),
            true,
        ),
    };
    result.unwrap_or_else(|error| {
        eprintln!("{error}");
        1
    })
}

fn setup_command(check: bool, assistant: Option<String>) -> Result<u8> {
    let mode = if check { SetupMode::Check } else { SetupMode::Apply };
    let mut port = platform::setup_port()?;
    let report = run_setup(mode, assistant.as_deref(), &mut *port)?;
    print!("{}", report.render());
    Ok(report.code)
}

fn load_run(path: Option<String>, only: Option<NamedRun>, verbose: bool) -> Result<u8> {
    let path = path.unwrap_or_else(config_path);
    let config = Config::load(&path)?;
    run(config, &path, only, verbose)
}

pub fn rules(config: &Config) -> Result<Rules> {
    let since = LocalTime::parse_iso(&config.since).ok_or_else(|| {
        Error::new(format!(
            "since {} is not an ISO local time such as 2026-11-29T20:54:50",
            config.since
        ))
    })?;
    Ok(Rules {
        apps: config.apps.clone(),
        min_seconds: config.min_minutes * 60.0,
        since,
        max_attempts: config.max_attempts,
        recording_threshold_sec: config.recording_threshold_sec,
        generate: config.generate,
    })
}

fn transcript_status(system: &HostSystem, recording: &str, named_only: bool) -> String {
    let mut status = match system.transcript_path(recording) {
        Some(path) => format!("transcribed {path}"),
        None => "transcribed, transcript missing".into(),
    };
    if named_only && system.config().generate {
        status.push_str("; generation requires run-one");
    }
    status
}

fn effective_named_only(system: &HostSystem, name: &str, entry: &Entry) -> bool {
    entry.named_only() && (entry.manual_minutes.is_some() || matches!(system.adjacent_report(name), Ok(false)))
}

fn completion_location(completion: &Completion) -> String {
    format!(" in {} ({})", completion.destination, completion.path)
}

fn effective_completion(system: &HostSystem, name: &str, entry: &Entry) -> Option<Completion> {
    if let Some(completion) = &entry.completed {
        return Some(completion.clone());
    }
    if matches!(entry.status, Status::Done | Status::Minutes)
        && let Some(route) = &entry.placed
    {
        let root = match system.resolve_destination(&route.destination) {
            Ok(Outcome::Done(root)) => Some(root),
            _ => None,
        };
        return Some(Completion {
            destination: route.destination.clone(),
            root,
            path: route.path.clone(),
            at: None,
        });
    }
    if entry.status == Status::Done {
        return Some(Completion {
            destination: RECORDINGS.into(),
            root: None,
            path: RelativePath::new(report_name(name)).ok()?,
            at: None,
        });
    }
    None
}

fn is_default_route(completion: &Completion, name: &str) -> bool {
    completion.destination == RECORDINGS && completion.path.as_str() == report_name(name)
}

fn is_untouched_default(system: &HostSystem, completion: &Completion, name: &str) -> bool {
    is_default_route(completion, name) && completion.root.as_deref() == Some(system.recordings_root())
}

fn completion_status_text(system: &HostSystem, name: &str, entry: &Entry, completion: &Completion) -> (String, String) {
    let status = report_status(system, completion);
    if is_untouched_default(system, completion, name) {
        let done = match status {
            ReportStatus::Placed => "report placed".into(),
            ReportStatus::Missing if !system.config().generate && entry.status == Status::Minutes => {
                transcript_status(system, name, effective_named_only(system, name, entry))
            }
            ReportStatus::Missing => "report missing".into(),
            ReportStatus::Unavailable => "report location unavailable".into(),
        };
        return (done, String::new());
    }
    let location = if entry.completed.is_none() && entry.placed.is_none() {
        String::new()
    } else {
        completion_location(completion)
    };
    (status.label().to_string(), location)
}

fn named_state(system: &HostSystem, entries: &Entries, name: &str) -> (String, Option<Completion>) {
    let Some(entry) = entries.get(name) else {
        return ("not considered".into(), None);
    };
    if let Some(completion) = effective_completion(system, name, entry) {
        let (state, _) = completion_status_text(system, name, entry, &completion);
        return (state, Some(completion));
    }
    let named_only = effective_named_only(system, name, entry);
    let state = if entry.status == Status::Minutes && (named_only || !system.config().generate) {
        let mut state = transcript_status(system, name, named_only);
        if !entry.reason.is_empty() {
            state = format!("{state} ({})", entry.reason);
        }
        state
    } else if !entry.reason.is_empty() {
        format!("{} ({})", entry.status.as_str(), entry.reason)
    } else {
        entry.status.as_str().to_string()
    };
    (state, None)
}

fn run(config: Config, config_file: &str, only: Option<NamedRun>, verbose: bool) -> Result<u8> {
    if let Err(error) = log::setup(&config.log_dir, verbose) {
        eprintln!("cannot write the log in {}: {error}", config.log_dir);
        return Ok(1);
    }
    let lock = match platform::take_lock(&config.lock_file) {
        Ok(Some(lock)) => lock,
        Ok(None) if only.is_some() => {
            eprintln!("Another runner is working; try again when it has finished.");
            return Ok(1);
        }
        Ok(None) => return Ok(0),
        Err(error) => {
            log::error(format!("the runner failed: {error}"));
            return Ok(1);
        }
    };
    let rules = match rules(&config) {
        Ok(rules) => rules,
        Err(error) => {
            log::error(format!("the runner failed: {error}"));
            return Ok(1);
        }
    };
    #[cfg(windows)]
    let mut rules = rules;
    let recordings = match resolve_recordings(&config) {
        Ok(recordings) => recordings,
        Err(error) => {
            log::error(format!("the runner did not start: {error}"));
            if !verbose {
                eprintln!("the runner did not start: {error}");
            }
            return Ok(1);
        }
    };
    let mut system = HostSystem::new(config, recordings)?;
    // A skill that differs from the one this program carries is the installation's fault, not a recording's: stop
    // before any recording is probed or tried, so that none of them uses up an attempt.
    let skill = match system.skill_dir() {
        Ok(skill) => skill,
        Err(error) => {
            log::error(format!("the runner did not start: {error}"));
            system.notify(
                "Minutes not made",
                "The runner's meeting-report skill is missing or out of date; run meeting-minutes-runner install.",
            );
            return Ok(1);
        }
    };
    let processing = ProcessingConfig::load(config_file, system.config(), &skill, system.recordings_root())?;
    #[cfg(windows)]
    {
        let replacement_key = processing.replacement_key();
        let minutes_wanted = system.config().generate;
        if (minutes_wanted || replacement_key.is_some())
            && platform::windows::lane_is_provisioned()
            && let Err(error) = platform::windows::ensure_self_check_record()
        {
            if let Some(key) = replacement_key {
                let message = format!("{key}: {error}");
                log::error(format!("replacements are off: {message}"));
                if minutes_wanted {
                    log::warn(format!("minutes are off: {message}"));
                }
                eprintln!("{message}");
                return Ok(1);
            } else {
                let message = error.to_string();
                log::warn(format!("minutes are off: {message}"));
                rules.generate = false;
            }
        }
    }
    if let Err(error) = platform::check_processing(&processing) {
        log::error(format!("the runner did not start: {error}"));
        eprintln!("{error}");
        return Ok(1);
    }
    system.set_processing(processing);
    if rules.generate {
        if let Err(error) = check_stage2_paths(&system, &skill) {
            log::error(format!("the runner did not start: {error}"));
            #[cfg(not(windows))]
            if !verbose {
                eprintln!("the runner did not start: {error}");
            }
            #[cfg(windows)]
            eprintln!("{error}");
            return Ok(1);
        }
        #[cfg(windows)]
        if let Err(error) = platform::windows::preflight_generation() {
            log::error(format!("the runner did not start: {error}"));
            eprintln!("{error}");
            return Ok(1);
        }
    }
    let mut runner = Runner::new(&system, rules, only.clone());
    let code = match runner.run() {
        Ok(reason) => {
            if only.is_some() || verbose {
                log::info(format!("finished: {reason}"));
            }
            if let Some(only) = &only {
                let (state, completion) = named_state(&system, &runner.entries, &only.name);
                println!("{}: {state}; {reason}", only.name);
                if !only.redo
                    && let Some(completion) = completion
                    && !is_default_route(&completion, &only.name)
                {
                    println!(
                        "to make it again, run: meeting-minutes-runner run-one {} --redo",
                        only.name
                    );
                }
            }
            0
        }
        Err(error) => {
            log::error(format!("the runner failed: {error}"));
            1
        }
    };
    drop(lock);
    Ok(code)
}

fn status(config: Option<String>) -> Result<u8> {
    let path = config.unwrap_or_else(config_path);
    let config = Config::load(&path)?;
    let recordings = resolve_recordings(&config)?;
    let mut system = HostSystem::new(config, recordings)?;
    let entries = system.load_state()?;
    let needs_processing = entries.values().any(|entry| {
        entry.status == Status::Done
            || (entry.completed.is_none()
                && entry.placed.is_some()
                && matches!(entry.status, Status::Done | Status::Minutes))
    });
    let processing = if needs_processing {
        system
            .skill_dir()
            .and_then(|skill| ProcessingConfig::load(&path, system.config(), &skill, system.recordings_root()))
            .map(|processing| system.set_processing(processing))
    } else {
        Ok(())
    };
    let processing_error = processing.err().map(|error| error.to_string());
    #[cfg(not(windows))]
    {
        let agent = if platform::agent_loaded() {
            "loaded"
        } else {
            "not loaded"
        };
        println!("agent: {agent}; recordings since {}", system.config().since);
    }
    #[cfg(windows)]
    {
        println!(
            "{}",
            watcher_status(
                platform::windows::watch_running(),
                platform::windows::watch_registered()
            )
        );
        println!("recordings since {}", system.config().since);
        if let Ok(Some(reason)) = platform::windows::self_check_off_reason() {
            let minutes_off = system.config().generate;
            let replacements_off = platform::windows::lanes::processing_has_replacement(&path)
                .unwrap_or_else(|_| Path::new(&path).with_file_name("processing.toml").exists());
            if minutes_off {
                println!("minutes off: {reason}");
            }
            if replacements_off {
                println!("replacements off: {reason}");
            }
        }
    }
    for (name, entry) in &entries {
        let adjacent_present = system.adjacent_report(name).unwrap_or(false);
        let completion = effective_completion(&system, name, entry);
        let (done, location) = if entry.status == Status::Done
            && !adjacent_present
            && let Some(error) = &processing_error
        {
            let location = entry
                .placed
                .as_ref()
                .map(|route| format!(" in {} ({})", route.destination, route.path))
                .unwrap_or_default();
            (format!("report location unavailable ({error})"), location)
        } else if let Some(completion) = completion {
            completion_status_text(&system, name, entry, &completion)
        } else if entry.status == Status::Minutes && adjacent_present {
            ("report placed".into(), String::new())
        } else if entry.status == Status::Minutes
            && (effective_named_only(&system, name, entry) || !system.config().generate)
        {
            (
                transcript_status(&system, name, effective_named_only(&system, name, entry)),
                String::new(),
            )
        } else {
            (entry.status.as_str().to_owned(), String::new())
        };
        let running = entry
            .running
            .map(|stage| format!(", stage {stage} running"))
            .unwrap_or_default();
        let reason = if entry.reason.is_empty() {
            String::new()
        } else {
            format!(", {}", entry.reason)
        };
        println!("{name}: {done}{location}{running}, attempts {}{reason}", entry.attempts);
    }
    if entries.is_empty() {
        println!("no recordings considered yet");
    }
    Ok(0)
}

fn install(args: &InstallArgs) -> Result<u8> {
    #[cfg(windows)]
    {
        install_windows(args)
    }
    #[cfg(not(windows))]
    {
        install_unix(args)
    }
}

#[cfg(windows)]
fn print_done(done: platform::windows::install::Done) -> Result<u8> {
    for line in &done.lines {
        if done.code == 0 {
            println!("{line}");
        } else {
            eprintln!("{line}");
        }
    }
    Ok(done.code)
}

#[cfg(windows)]
fn watcher_status(running: Result<bool>, at_logon: Result<bool>) -> String {
    let running = match running {
        Ok(true) => "running".to_string(),
        Ok(false) => "not running".to_string(),
        Err(error) => format!("unknown ({error})"),
    };
    let at_logon = match at_logon {
        Ok(true) => "starts by itself at logon".to_string(),
        Ok(false) => "does not start by itself at logon".to_string(),
        Err(error) => format!("unknown whether it starts by itself at logon ({error})"),
    };
    format!("watcher: {running}; {at_logon}")
}

enum FirstSettingsError {
    Missing(String),
    InvalidSince(String),
}

/// Builds the first settings for every system. `transcription_only` writes `"generate": false` and makes
/// `--self-name` and `claude` optional.
fn first_settings(args: &InstallArgs, transcription_only: bool) -> std::result::Result<Config, FirstSettingsError> {
    let self_name = if transcription_only {
        args.self_name.clone().unwrap_or_default()
    } else {
        let Some(self_name) = &args.self_name else {
            return Err(FirstSettingsError::Missing(
                "--self-name is needed the first time: your name as it appears on your own tile.".into(),
            ));
        };
        self_name.clone()
    };
    let claude = if transcription_only {
        match &args.claude {
            Some(claude) => absolute(&expand_user(claude)),
            None => String::new(),
        }
    } else {
        let Some(claude) = args.claude.clone().or_else(|| platform::which("claude")) else {
            return Err(FirstSettingsError::Missing(
                "claude is not on PATH; pass --claude.".into(),
            ));
        };
        // Not the versioned file that claude links to, which an update removes.
        absolute(&expand_user(&claude))
    };
    let since = match &args.since {
        Some(since) if LocalTime::parse_iso(since).is_some() => since.clone(),
        Some(since) => {
            return Err(FirstSettingsError::InvalidSince(format!(
                "--since {since} is not an ISO local time"
            )));
        }
        None => platform::local_now().0.to_string(),
    };
    let recordings = args.recordings.as_ref().map(|recordings| expand_user(recordings));
    let venv_python = args.venv_python.clone().unwrap_or_else(platform::default_venv_python);
    let mut config = Config::new(recordings, self_name, since, claude, expand_user(&venv_python));
    if transcription_only {
        config.generate = false;
    }
    if let Some(apps) = &args.apps {
        config.apps = apps.split(',').map(String::from).collect();
    }
    Ok(config)
}

#[cfg(windows)]
fn install_windows(args: &InstallArgs) -> Result<u8> {
    use platform::windows::install::{LaneSetup, Layout, SettingsAction, SystemPort, install_with_lanes};

    let path = config_path();
    let existing = match fs::symlink_metadata(&path) {
        Ok(_) => Some(Config::load(&path)?),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => None,
        Err(error) => return Err(error).context(|| format!("reading {path}")),
    };
    let mut minutes_requested = false;
    let (config, action) = match existing {
        Some(config) => {
            if args.transcription_only {
                if config.generate {
                    let mut updated = config;
                    updated.generate = false;
                    (
                        updated,
                        SettingsAction::DisableGenerate {
                            transcription_only: true,
                        },
                    )
                } else {
                    (config, SettingsAction::Keep)
                }
            } else if args.self_name.is_some() {
                minutes_requested = true;
                let mut updated = config;
                if let Some(name) = &args.self_name {
                    updated.self_name = name.clone();
                }
                if let Some(claude) = &args.claude {
                    updated.claude = absolute(&expand_user(claude));
                } else if (updated.claude.is_empty() || !Path::new(&updated.claude).is_file())
                    && let Some(claude) = platform::which("claude")
                {
                    updated.claude = absolute(&expand_user(&claude));
                }
                if updated.claude.is_empty() || !Path::new(&updated.claude).is_file() {
                    let missing = if updated.claude.is_empty() {
                        "claude".to_string()
                    } else {
                        updated.claude.clone()
                    };
                    eprintln!("Missing: {missing}");
                    return Ok(2);
                }
                (updated, SettingsAction::Keep)
            } else if config.generate {
                minutes_requested = true;
                if config.claude.is_empty() || !Path::new(&config.claude).is_file() {
                    let missing = if config.claude.is_empty() {
                        "claude".to_string()
                    } else {
                        config.claude.clone()
                    };
                    eprintln!("Missing: {missing}");
                    return Ok(2);
                }
                (config, SettingsAction::Keep)
            } else {
                (config, SettingsAction::Keep)
            }
        }
        None => {
            if args.transcription_only || args.self_name.is_none() {
                let config = match first_settings(args, true) {
                    Ok(config) => config,
                    Err(FirstSettingsError::Missing(message)) => {
                        eprintln!("{message}");
                        return Ok(2);
                    }
                    Err(FirstSettingsError::InvalidSince(message)) => return Err(Error::new(message)),
                };
                (config, SettingsAction::New)
            } else {
                minutes_requested = true;
                let mut config = match first_settings(args, false) {
                    Ok(config) => config,
                    Err(FirstSettingsError::Missing(message)) => {
                        eprintln!("{message}");
                        return Ok(2);
                    }
                    Err(FirstSettingsError::InvalidSince(message)) => return Err(Error::new(message)),
                };
                config.generate = false;
                (config, SettingsAction::New)
            }
        }
    };
    resolve_recordings(&config)?;
    if let Some(recordings) = &config.recordings
        && !Path::new(recordings).exists()
    {
        eprintln!("Missing: {recordings}");
        return Ok(2);
    }
    if !Path::new(&config.venv_python).exists() {
        eprintln!("Missing: {}", config.venv_python);
        return Ok(2);
    }
    let current = std::env::current_exe().context(|| "finding this program".into())?;
    let source_program = current.to_string_lossy().into_owned();
    let source_watch = current
        .parent()
        .map(|folder| join(&folder.to_string_lossy(), "meeting-minutes-runner-watch.exe"))
        .unwrap_or_default();
    let source_minutes = current
        .parent()
        .map(|folder| join(&folder.to_string_lossy(), platform::windows::MINUTES_PROGRAM))
        .unwrap_or_default();
    let layout = Layout {
        config_path: path,
        skill_dir: platform::installed_skill(),
        installed_program: platform::installed_program(),
        installed_watch: platform::windows::installed_watch_program(),
        installed_minutes: platform::windows::installed_minutes_program(),
        runner_lock: config.lock_file.clone(),
        support_dir: platform::support_dir(),
        source_program,
        source_watch,
        source_minutes,
    };
    let lane = LaneSetup {
        skill_venv_python: config.venv_python.clone(),
        ffmpeg: platform::which("ffmpeg").unwrap_or_default(),
        ffprobe: platform::which("ffprobe").unwrap_or_default(),
        minutes_requested,
    };
    let mut port = SystemPort {
        watch_lock: platform::windows::watch_lock_path(),
        stop_event: platform::windows::watch_event_name(),
        support_dir: layout.support_dir.clone(),
    };
    let done = install_with_lanes(&config, action, &layout, !args.no_autostart, &mut port, Some(&lane))?;
    if done.code == 0 {
        println!("It handles recordings that started from {} on.", config.since);
    }
    print_done(done)
}

#[cfg(not(windows))]
fn install_unix(args: &InstallArgs) -> Result<u8> {
    if args.no_autostart {
        return Err(Error::new("--no-autostart is only available on Windows"));
    }
    let path = config_path();
    platform::remove_program_leftovers(&platform::support_dir())?;
    let transcription_only = args.transcription_only;
    let config = if Path::new(&path).exists() {
        let config = Config::load(&path)?;
        println!("Keeping the settings in {path}.");
        if transcription_only && config.generate {
            let mut updated = config;
            updated.generate = false;
            updated.save(&path)?;
            println!("Changed \"generate\" to false in {path} for --transcription-only.");
            updated
        } else {
            config
        }
    } else {
        let config = match first_settings(args, transcription_only) {
            Ok(config) => config,
            Err(FirstSettingsError::Missing(message)) => {
                eprintln!("{message}");
                return Ok(2);
            }
            Err(FirstSettingsError::InvalidSince(message)) => return Err(Error::new(message)),
        };
        config.save(&path)?;
        println!("Wrote the settings to {path}.");
        config
    };
    let recordings = resolve_recordings(&config)?;
    if let Some(configured) = &config.recordings
        && !Path::new(configured).exists()
    {
        eprintln!("Missing: {configured}");
        return Ok(2);
    }
    if !Path::new(&config.venv_python).exists() {
        eprintln!("Missing: {}", config.venv_python);
        return Ok(2);
    }
    if config.generate && (config.claude.is_empty() || !Path::new(&config.claude).exists()) {
        let missing = if config.claude.is_empty() {
            "claude".to_string()
        } else {
            config.claude.clone()
        };
        eprintln!("Missing: {missing}");
        return Ok(2);
    }
    let skill = platform::installed_skill();
    skill::install(&skill)?;
    let program = install_program()?;
    let watched = watched_recordings(&config, &recordings);
    let agent = platform::install_agent(&program, watched, &config.log_dir)?;
    println!("Installed {program}, the skill in {skill}, and loaded the agent from {agent}.");
    println!("It handles recordings that started from {} on.", config.since);
    Ok(0)
}

/// An explicit recordings string is written to the LaunchAgent as it was before, even when its resolved path differs.
#[cfg(not(windows))]
fn watched_recordings<'a>(config: &'a Config, resolved: &'a str) -> &'a str {
    config.recordings.as_deref().unwrap_or(resolved)
}

/// Refuse stage 2 before any recording is attempted when a path would alter its permission rules.
fn check_stage2_paths(system: &HostSystem, skill: &str) -> Result<()> {
    let config = system.config();
    crate::stages::check_stage2_path("job", &join(&config.jobs_dir, ".processing-v1"))?;
    crate::stages::check_stage2_path("skill", skill)?;
    #[cfg(not(windows))]
    {
        let python = &config.venv_python;
        crate::stages::check_stage2_path("python", python)?;
        let venv = crate::files::parent(&crate::files::parent(python));
        crate::stages::check_stage2_path("python", &venv)?;
        crate::stages::check_stage2_path("python", &platform::unix::python_home(&venv))?;
    }
    Ok(())
}

/// Copies this program to where the agent starts it, so that a new build reaches the agent only by `install`.
#[cfg(not(windows))]
fn install_program() -> Result<String> {
    let target = platform::installed_program();
    let current = std::env::current_exe().context(|| "finding this program".into())?;
    crate::files::place_program(&current, &target, &platform::support_dir())?;
    Ok(target)
}

fn uninstall() -> Result<u8> {
    #[cfg(windows)]
    {
        uninstall_windows()
    }
    #[cfg(not(windows))]
    {
        uninstall_unix()
    }
}

#[cfg(windows)]
fn uninstall_windows() -> Result<u8> {
    use platform::windows::install::{Layout, SystemPort};

    let support = platform::support_dir();
    let path = config_path();
    let runner_lock = Config::load(&path)
        .map(|config| config.lock_file)
        .unwrap_or_else(|_| join(&support, "runner.lock"));
    let layout = Layout {
        config_path: path,
        skill_dir: platform::installed_skill(),
        installed_program: platform::installed_program(),
        installed_watch: platform::windows::installed_watch_program(),
        installed_minutes: platform::windows::installed_minutes_program(),
        runner_lock,
        support_dir: support,
        source_program: String::new(),
        source_watch: String::new(),
        source_minutes: String::new(),
    };
    let mut port = SystemPort {
        watch_lock: platform::windows::watch_lock_path(),
        stop_event: platform::windows::watch_event_name(),
        support_dir: layout.support_dir.clone(),
    };
    let done = platform::windows::install::uninstall(&layout, &mut port)?;
    print_done(done)
}

#[cfg(not(windows))]
fn uninstall_unix() -> Result<u8> {
    let removed = platform::uninstall_agent()?;
    let support = platform::support_dir();
    let program = platform::installed_program();
    let leftover = platform::remove_program(&program, &support)?;
    if let Some(folder) = Path::new(&program).parent() {
        let _ = fs::remove_dir(folder);
    }
    let skill = platform::installed_skill();
    skill::remove(&skill)?;
    // The folder that held it, when nothing else is left there.
    if let Some(folder) = Path::new(&skill).parent() {
        let _ = fs::remove_dir(folder);
    }
    println!(
        "{}",
        if removed {
            "Unloaded the agent and removed it."
        } else {
            "The agent was not installed."
        }
    );
    println!("Removed the program and the skill, if they were there.");
    if let Some(leftover) = leftover {
        println!(
            "The running program was moved to {leftover}; that one file stays and can be deleted once this command has ended."
        );
    }
    println!("Settings, state and logs are kept: {support}");
    Ok(0)
}

fn expand_user(path: &str) -> String {
    match path.strip_prefix('~') {
        Some("") => home(),
        Some(rest) if rest.starts_with('/') || (cfg!(windows) && rest.starts_with('\\')) => {
            format!("{}{rest}", home())
        }
        _ => path.to_string(),
    }
}

fn absolute(path: &str) -> String {
    if Path::new(path).is_absolute() {
        return path.to_string();
    }
    let here = std::env::current_dir()
        .map(|dir| dir.to_string_lossy().into_owned())
        .unwrap_or_default();
    join(&here, path)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn args(text: &str) -> Vec<String> {
        text.split_whitespace().map(String::from).collect()
    }

    #[test]
    fn the_commands_and_their_options_are_read() {
        assert_eq!(
            parse(&args("run")),
            Ok(Command::Run {
                verbose: false,
                config: None
            })
        );
        assert_eq!(
            parse(&args("run -v --config /c.json")),
            Ok(Command::Run {
                verbose: true,
                config: Some("/c.json".into())
            })
        );
        assert_eq!(
            parse(&args("run-one --config=/c.json /rec/a.mp4")),
            Ok(Command::RunOne {
                recording: "/rec/a.mp4".into(),
                config: Some("/c.json".into()),
                redo: false
            })
        );
        assert_eq!(
            parse(&args("run-one /rec/a.mp4 --redo")),
            Ok(Command::RunOne {
                recording: "/rec/a.mp4".into(),
                config: None,
                redo: true
            })
        );
        let install = parse(&args("install --self-name Ada --apps GoogleMeet,ZoomWeb")).unwrap();
        assert_eq!(
            install,
            Command::Install(InstallArgs {
                self_name: Some("Ada".into()),
                apps: Some("GoogleMeet,ZoomWeb".into()),
                ..InstallArgs::default()
            })
        );
        assert_eq!(
            parse(&args("install --transcription-only")).unwrap(),
            Command::Install(InstallArgs {
                transcription_only: true,
                ..InstallArgs::default()
            })
        );
        assert_eq!(
            parse(&args("install --no-autostart")).unwrap(),
            Command::Install(InstallArgs {
                no_autostart: true,
                ..InstallArgs::default()
            })
        );
        assert_eq!(
            parse(&args("setup")),
            Ok(Command::Setup {
                check: false,
                assistant: None
            })
        );
        assert_eq!(
            parse(&args("setup --check --assistant C:/pkg/meeting-assistant.exe")),
            Ok(Command::Setup {
                check: true,
                assistant: Some("C:/pkg/meeting-assistant.exe".into())
            })
        );
        assert_eq!(parse(&args("uninstall")), Ok(Command::Uninstall));
    }

    #[test]
    fn first_settings_for_transcription_only_need_no_name_or_claude() {
        let install = InstallArgs {
            transcription_only: true,
            since: Some("2026-11-29T20:54:50".into()),
            recordings: Some("/rec".into()),
            venv_python: Some("/venv/python".into()),
            apps: Some("GoogleMeet".into()),
            ..InstallArgs::default()
        };
        let config = first_settings(&install, true).unwrap_or_else(|_| panic!("settings"));
        assert!(!config.generate);
        assert_eq!(config.self_name, "");
        assert_eq!(config.claude, "");
        assert_eq!(config.apps, ["GoogleMeet"]);
        assert_eq!(config.since, "2026-11-29T20:54:50");
        assert_eq!(config.recordings.as_deref(), Some("/rec"));
    }

    #[test]
    fn first_settings_without_recordings_leave_the_key_out() {
        let install = InstallArgs {
            transcription_only: true,
            since: Some("2026-11-29T20:54:50".into()),
            venv_python: Some("/venv/python".into()),
            ..InstallArgs::default()
        };
        let config = first_settings(&install, true).unwrap_or_else(|_| panic!("settings"));
        assert!(config.recordings.is_none());
        let text = crate::files::to_json(&config, 2);
        assert!(!text.contains("\"recordings\""), "{text}");
        assert!(!text.contains("\"meeting_assistant\""), "{text}");
    }

    #[test]
    fn a_mistyped_command_line_is_refused() {
        assert!(parse(&[]).is_err());
        assert!(parse(&args("run --verbos")).is_err());
        assert!(parse(&args("run-one")).is_err());
        assert!(parse(&args("install --self-name")).is_err());
        assert!(parse(&args("setup --assistant")).is_err());
        assert!(parse(&args("uninstall now")).is_err());
        assert!(parse(&args("start")).is_err());
    }

    #[test]
    fn a_tilde_means_the_home_folder() {
        assert_eq!(expand_user("~/Movies"), format!("{}/Movies", home()));
        assert_eq!(expand_user("~"), home());
        assert_eq!(expand_user("/abs/~x"), "/abs/~x");
        assert_eq!(expand_user("~other/x"), "~other/x");
    }

    #[cfg(not(windows))]
    #[test]
    fn the_agent_watches_explicit_recordings_verbatim_and_discovered_resolved_folder() {
        use crate::platform::unix::launchagent;
        let program = ["/bin/meeting-minutes-runner".to_string(), "run".to_string()];
        let resolved = "/private/tmp/MeetingAssistant";
        let mut config = Config::new(
            Some("/tmp/rec-link/".into()),
            "A".into(),
            "2026-11-29".into(),
            "/c".into(),
            "/p".into(),
        );
        let explicit = launchagent::property_list(&program, watched_recordings(&config, resolved), "/logs", "/bin");
        assert_eq!(
            explicit,
            launchagent::property_list(&program, "/tmp/rec-link/", "/logs", "/bin")
        );
        assert!(explicit.contains("<string>/tmp/rec-link/</string>"), "{explicit}");
        assert!(!explicit.contains(resolved), "{explicit}");

        config.recordings = None;
        let discovered = launchagent::property_list(&program, watched_recordings(&config, resolved), "/logs", "/bin");
        assert_eq!(
            discovered,
            launchagent::property_list(&program, resolved, "/logs", "/bin")
        );
        assert!(
            discovered.contains(&format!("<string>{resolved}</string>")),
            "{discovered}"
        );
    }

    #[cfg(not(windows))]
    #[test]
    fn no_autostart_is_refused_outside_windows() {
        let error = install(&InstallArgs {
            no_autostart: true,
            ..InstallArgs::default()
        })
        .unwrap_err();
        assert!(error.to_string().contains("--no-autostart"), "{error}");
    }

    #[cfg(windows)]
    #[test]
    fn status_reports_unknown_with_the_reason_when_the_lock_or_logon_entry_cannot_be_read() {
        let line = watcher_status(Err(Error::new("lock unreadable")), Ok(false));
        assert!(line.contains("unknown"), "{line}");
        assert!(line.contains("lock unreadable"), "{line}");
        assert!(!line.contains("not running"), "{line}");
        let line = watcher_status(Ok(true), Err(Error::new("registry denied")));
        assert!(line.contains("unknown"), "{line}");
        assert!(line.contains("registry denied"), "{line}");
        assert!(!line.contains("does not start"), "{line}");
        let line = watcher_status(Ok(true), Ok(true));
        assert_eq!(line, "watcher: running; starts by itself at logon");
    }

    #[cfg(windows)]
    #[test]
    fn a_backslash_after_the_tilde_means_the_home_folder_on_windows() {
        assert_eq!(expand_user("~\\Movies"), format!("{}\\Movies", home()));
    }
}
