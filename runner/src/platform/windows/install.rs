//! Windows installation and removal in the order their results decide, through a small port for the logon entry
//! and the watcher loop.

use std::fs;
use std::path::Path;
use std::time::Duration;

use crate::config::Config;
use crate::error::Result;
use crate::files;
use crate::platform;
use crate::skill;

use super::registry::{self, Removal};
use super::watch;

const END_TIMEOUT: Duration = Duration::from_secs(15);

pub enum SettingsAction {
    /// First installation: write the settings.
    New,
    /// Existing settings are kept as they are.
    Keep,
    /// Existing settings had `generate: true`; they were changed to false in memory and must be written.
    DisableGenerate { transcription_only: bool },
}

pub struct Layout {
    pub config_path: String,
    pub skill_dir: String,
    pub installed_program: String,
    pub installed_watch: String,
    /// The minutes program, installed beside the runner.
    pub installed_minutes: String,
    pub runner_lock: String,
    pub support_dir: String,
    pub source_program: String,
    pub source_watch: String,
    pub source_minutes: String,
}

pub struct Done {
    pub code: u8,
    pub lines: Vec<String>,
}

/// The lane settings an installing command reconciles after placing the skill and programs.
pub struct LaneSetup {
    pub skill_venv_python: String,
    pub ffmpeg: String,
    pub ffprobe: String,
    pub minutes_requested: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LogonEntry {
    Absent,
    Removed,
    Other,
}

/// The system effects whose order `install` and `uninstall` branch on: the logon entry and the watcher loop.
pub trait WatchPort {
    fn is_registered(&mut self, program: &str) -> Result<bool>;
    fn register(&mut self, program: &str) -> Result<()>;
    fn unregister(&mut self, program: &str) -> Result<LogonEntry>;
    fn is_loop_running(&mut self) -> Result<bool>;
    fn end_loop(&mut self, timeout: Duration) -> Result<()>;
    fn start_loop(&mut self, program: &str) -> Result<()>;
}

pub struct SystemPort {
    pub watch_lock: String,
    pub stop_event: String,
    pub support_dir: String,
}

impl WatchPort for SystemPort {
    fn is_registered(&mut self, program: &str) -> Result<bool> {
        registry::is_registered(program)
    }

    fn register(&mut self, program: &str) -> Result<()> {
        if super::test_watcher_unarmed() {
            return Ok(());
        }
        registry::register(program)
    }

    fn unregister(&mut self, program: &str) -> Result<LogonEntry> {
        Ok(match registry::unregister(program)? {
            Removal::Absent => LogonEntry::Absent,
            Removal::Removed => LogonEntry::Removed,
            Removal::Other => LogonEntry::Other,
        })
    }

    fn is_loop_running(&mut self) -> Result<bool> {
        watch::loop_running(&self.watch_lock)
    }

    fn end_loop(&mut self, timeout: Duration) -> Result<()> {
        watch::end_loop(&self.watch_lock, &self.stop_event, timeout)
    }

    fn start_loop(&mut self, program: &str) -> Result<()> {
        if super::test_watcher_unarmed() {
            return Ok(());
        }
        watch::start_loop(program, &self.watch_lock, &self.support_dir)
    }
}

pub fn install(
    config: &Config,
    action: SettingsAction,
    layout: &Layout,
    autostart: bool,
    port: &mut dyn WatchPort,
) -> Result<Done> {
    install_with_lanes(config, action, layout, autostart, port, None)
}

pub fn install_with_lanes(
    config: &Config,
    action: SettingsAction,
    layout: &Layout,
    autostart: bool,
    port: &mut dyn WatchPort,
    lane: Option<&LaneSetup>,
) -> Result<Done> {
    if !Path::new(&layout.source_watch).is_file() {
        return Ok(Done {
            code: 2,
            lines: vec![format!("Missing: {}", layout.source_watch)],
        });
    }
    if !Path::new(&layout.source_program).is_file() {
        return Ok(Done {
            code: 2,
            lines: vec![format!("Missing: {}", layout.source_program)],
        });
    }
    if !Path::new(&layout.source_minutes).is_file() {
        return Ok(Done {
            code: 2,
            lines: vec![format!("Missing: {}", layout.source_minutes)],
        });
    }
    let _lock = match platform::take_lock(&layout.runner_lock)? {
        Some(lock) => lock,
        None => {
            return Ok(Done {
                code: 1,
                lines: vec!["A recording is being worked on; try again later.".into()],
            });
        }
    };
    if port.is_loop_running()? {
        port.end_loop(END_TIMEOUT)?;
    }
    platform::remove_program_leftovers(&layout.support_dir)?;
    let mut lines = Vec::new();
    match action {
        SettingsAction::New => {
            let mut saved = config.clone();
            if lane.is_some_and(|lane| lane.minutes_requested) {
                saved.generate = false;
            }
            saved.save(&layout.config_path)?;
            lines.push(format!("Wrote the settings to {}.", layout.config_path));
        }
        SettingsAction::Keep => {
            lines.push(format!("Keeping the settings in {}.", layout.config_path));
        }
        SettingsAction::DisableGenerate { transcription_only } => {
            let mut updated = config.clone();
            updated.generate = false;
            updated.save(&layout.config_path)?;
            if transcription_only {
                lines.push(format!(
                    "Changed \"generate\" to false in {} for --transcription-only.",
                    layout.config_path
                ));
            } else {
                lines.push(format!(
                    "Changed \"generate\" to false in {}: minutes are not available on Windows yet.",
                    layout.config_path
                ));
            }
        }
    }
    if skill::check(&layout.skill_dir).is_err() {
        skill::install(&layout.skill_dir)?;
    }
    files::place_program(
        Path::new(&layout.source_program),
        &layout.installed_program,
        &layout.support_dir,
    )?;
    files::place_program(
        Path::new(&layout.source_watch),
        &layout.installed_watch,
        &layout.support_dir,
    )?;
    files::place_program(
        Path::new(&layout.source_minutes),
        &layout.installed_minutes,
        &layout.support_dir,
    )?;
    lines.push(format!(
        "Installed {}, {} and {} and the skill in {}.",
        layout.installed_program, layout.installed_watch, layout.installed_minutes, layout.skill_dir
    ));
    let mut lane_failure: Option<String> = None;
    if let Some(lane) = lane {
        let wanted_minutes = lane.minutes_requested;
        let replacement = match super::lanes::processing_has_replacement(&layout.config_path) {
            Ok(replacement) => Some(replacement),
            Err(error) => {
                lane_failure = Some(error.to_string());
                if wanted_minutes {
                    lines.push(format!("Minutes were left off: {error}"));
                    lines.push("The transcription-only installation still works.".into());
                    let mut updated = config.clone();
                    updated.generate = false;
                    let on_disk = Config::load(&layout.config_path).ok();
                    if on_disk.as_ref() != Some(&updated) {
                        updated.save(&layout.config_path)?;
                    }
                } else {
                    lines.push(format!("Replacement scripts were left off: {error}"));
                }
                None
            }
        };
        if let Some(replacement) = replacement {
            let wanted_container = wanted_minutes || replacement;
            if wanted_container {
                let sources = super::runtime::RuntimeSources {
                    skill_venv_python: lane.skill_venv_python.clone(),
                    ffmpeg: lane.ffmpeg.clone(),
                    ffprobe: lane.ffprobe.clone(),
                };
                match super::lanes::ensure(&layout.support_dir, &layout.skill_dir, &sources) {
                    Ok(detail) => {
                        lines.push(format!("{detail}."));
                        if wanted_minutes {
                            let mut final_config = config.clone();
                            final_config.generate = true;
                            let on_disk = Config::load(&layout.config_path).ok();
                            if on_disk.as_ref() != Some(&final_config) {
                                final_config.save(&layout.config_path)?;
                                lines.push(format!("Turned minutes on in {}.", layout.config_path));
                            }
                        }
                    }
                    Err(error) => {
                        lane_failure = Some(error.to_string());
                        if wanted_minutes {
                            lines.push(format!("Minutes were left off: {error}"));
                            lines.push("The transcription-only installation still works.".into());
                            // Keep the fields the caller passed, including any updated name or claude.
                            let mut updated = config.clone();
                            updated.generate = false;
                            let on_disk = Config::load(&layout.config_path).ok();
                            if on_disk.as_ref() != Some(&updated) {
                                updated.save(&layout.config_path)?;
                            }
                        } else {
                            lines.push(format!("Replacement scripts were left off: {error}"));
                        }
                    }
                }
            } else {
                match super::lanes::remove_all_if_present(&layout.support_dir, &layout.skill_dir) {
                Ok(true) => lines.push(
                    "Removed the AppContainer profile, its read grants, the runtime copies and the self-check record."
                        .into(),
                ),
                Ok(false) => {}
                Err(error) => {
                    lane_failure = Some(error.to_string());
                    lines.push(format!("Removing the container lane failed: {error}"));
                }
            }
            }
        }
    }
    if autostart {
        port.register(&layout.installed_watch)?;
        port.start_loop(&layout.installed_watch)?;
        let minutes_on = Config::load(&layout.config_path)
            .map(|config| config.generate)
            .unwrap_or(config.generate);
        if minutes_on {
            lines.push(
                "New recordings are transcribed and minutes are made by themselves from now on and at every logon."
                    .into(),
            );
        } else {
            lines.push("New recordings are transcribed by themselves from now on and at every logon.".into());
        }
        lines.push(
            "To work by hand, use `meeting-minutes-runner run` or `meeting-minutes-runner run-one <recording.mp4>`."
                .into(),
        );
    } else {
        let entry = port.unregister(&layout.installed_watch)?;
        if entry == LogonEntry::Other {
            lines.push("Left the logon entry alone because it names another program.".into());
        }
        lines.push(
            "Nothing starts automatically; run `meeting-minutes-runner run` or `meeting-minutes-runner run-one <recording.mp4>` by hand."
                .into(),
        );
    }
    Ok(Done {
        code: if lane_failure.is_some() { 1 } else { 0 },
        lines,
    })
}

pub fn uninstall(layout: &Layout, port: &mut dyn WatchPort) -> Result<Done> {
    let _lock = match platform::take_lock(&layout.runner_lock)? {
        Some(lock) => lock,
        None => {
            return Ok(Done {
                code: 1,
                lines: vec!["A recording is being worked on; try again later.".into()],
            });
        }
    };
    if port.is_loop_running()? {
        port.end_loop(END_TIMEOUT)?;
    }
    let entry = port.unregister(&layout.installed_watch)?;
    let (removed_lane, lane_failure) = match super::lanes::remove_all_if_present(&layout.support_dir, &layout.skill_dir)
    {
        Ok(removed) => (removed, None),
        Err(error) => (false, Some(error.to_string())),
    };
    let mut leftovers = Vec::new();
    for program in [
        &layout.installed_program,
        &layout.installed_watch,
        &layout.installed_minutes,
    ] {
        if let Some(leftover) = platform::remove_program(program, &layout.support_dir)? {
            leftovers.push(leftover);
        }
    }
    if let Some(folder) = Path::new(&layout.installed_program).parent() {
        let _ = fs::remove_dir(folder);
    }
    skill::remove(&layout.skill_dir)?;
    if let Some(folder) = Path::new(&layout.skill_dir).parent() {
        let _ = fs::remove_dir(folder);
    }
    let mut lines =
        vec!["Removed the watcher, its logon entry, the programs and the skill, if they were there.".into()];
    if removed_lane {
        lines.push(
            "Removed the AppContainer profile, its read grants, the runtime copies and the self-check record.".into(),
        );
    }
    if let Some(error) = lane_failure {
        lines.push(format!("Removing the container lane failed: {error}"));
    }
    if entry == LogonEntry::Other {
        lines.push("Left the logon entry alone because it names another program.".into());
    }
    for leftover in leftovers {
        lines.push(format!(
            "The running program was moved to {leftover}; that one file stays and can be deleted once this command has ended."
        ));
    }
    lines.push(format!(
        "Settings, state, logs and transcripts are kept: {}",
        layout.support_dir
    ));
    Ok(Done {
        code: if lines
            .iter()
            .any(|line| line.starts_with("Removing the container lane failed"))
        {
            1
        } else {
            0
        },
        lines,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::error::Error;
    use std::path::PathBuf;
    use std::sync::atomic::{AtomicU32, Ordering};
    use std::time::{SystemTime, UNIX_EPOCH};

    static COUNTER: AtomicU32 = AtomicU32::new(0);

    struct TempDir(PathBuf);

    impl TempDir {
        fn new() -> TempDir {
            let count = COUNTER.fetch_add(1, Ordering::Relaxed);
            let nanos = SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .unwrap_or_default()
                .as_nanos();
            let path = std::env::temp_dir().join(format!("mmr-install-test-{}-{nanos}-{count}", std::process::id()));
            fs::create_dir_all(&path).unwrap();
            TempDir(path)
        }

        fn path(&self, name: &str) -> String {
            crate::stages::join(&self.0.to_string_lossy(), name)
        }
    }

    impl Drop for TempDir {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    #[derive(Default)]
    struct FakePort {
        registered: Option<String>,
        running: bool,
        fail_end: bool,
        calls: Vec<String>,
    }

    impl WatchPort for FakePort {
        fn is_registered(&mut self, program: &str) -> Result<bool> {
            Ok(self.registered.as_deref() == Some(program))
        }

        fn register(&mut self, program: &str) -> Result<()> {
            self.calls.push("register".into());
            self.registered = Some(program.to_string());
            Ok(())
        }

        fn unregister(&mut self, program: &str) -> Result<LogonEntry> {
            self.calls.push("unregister".into());
            match self.registered.take() {
                None => Ok(LogonEntry::Absent),
                Some(value) if value == program => Ok(LogonEntry::Removed),
                Some(value) => {
                    self.registered = Some(value);
                    Ok(LogonEntry::Other)
                }
            }
        }

        fn is_loop_running(&mut self) -> Result<bool> {
            Ok(self.running)
        }

        fn end_loop(&mut self, _timeout: Duration) -> Result<()> {
            self.calls.push("end".into());
            if self.fail_end {
                return Err(Error::new("the watcher loop did not end within 15 s"));
            }
            self.running = false;
            Ok(())
        }

        fn start_loop(&mut self, program: &str) -> Result<()> {
            self.calls.push(format!("start {program}"));
            self.running = true;
            Ok(())
        }
    }

    struct Fixture {
        tmp: TempDir,
        layout: Layout,
        config: Config,
        profile: String,
    }

    impl Fixture {
        fn new() -> Fixture {
            let tmp = TempDir::new();
            let support = tmp.path("support");
            fs::create_dir_all(&support).unwrap();
            let source_program = tmp.path("source/meeting-minutes-runner.exe");
            let source_watch = tmp.path("source/meeting-minutes-runner-watch.exe");
            let source_minutes = tmp.path("source/meeting-minutes.exe");
            fs::create_dir_all(tmp.path("source")).unwrap();
            fs::write(&source_program, b"main program").unwrap();
            fs::write(&source_watch, b"watch program").unwrap();
            fs::write(&source_minutes, b"minutes program").unwrap();
            let layout = Layout {
                config_path: crate::stages::join(&support, "config.json"),
                skill_dir: crate::stages::join(&support, "meeting-report"),
                installed_program: crate::stages::join(&support, "bin/meeting-minutes-runner.exe"),
                installed_watch: crate::stages::join(&support, "bin/meeting-minutes-runner-watch.exe"),
                installed_minutes: crate::stages::join(&support, "bin/meeting-minutes.exe"),
                runner_lock: crate::stages::join(&support, "runner.lock"),
                support_dir: support,
                source_program,
                source_watch,
                source_minutes,
            };
            let mut config = Config::new(
                Some(tmp.path("recordings")),
                String::new(),
                "2026-01-01T00:00:00".into(),
                String::new(),
                tmp.path("python.exe"),
            );
            config.generate = false;
            config.state_file = tmp.path("support/state.json");
            config.lock_file = layout.runner_lock.clone();
            config.jobs_dir = tmp.path("support/jobs");
            config.staging_dir = tmp.path("support/staging");
            config.log_dir = tmp.path("support/logs");
            let profile = format!(
                "MeetingMinutesRunner.Test.install.{}.{}",
                std::process::id(),
                COUNTER.fetch_add(1, Ordering::Relaxed)
            );
            Fixture {
                tmp,
                layout,
                config,
                profile,
            }
        }

        fn with_test<R>(&self, f: impl FnOnce() -> R) -> R {
            crate::platform::windows::with_test_installation(&self.layout.support_dir, &self.profile, f)
        }

        fn install(&self, action: SettingsAction, port: &mut FakePort) -> Result<Done> {
            self.with_test(|| install(&self.config, action, &self.layout, true, port))
        }

        fn install_without_autostart(&self, action: SettingsAction, port: &mut FakePort) -> Result<Done> {
            self.with_test(|| install(&self.config, action, &self.layout, false, port))
        }

        fn uninstall(&self, port: &mut FakePort) -> Result<Done> {
            self.with_test(|| uninstall(&self.layout, port))
        }
    }

    #[test]
    fn a_first_installation_places_both_programs_the_skill_and_settings_and_starts_the_watch() {
        let fixture = Fixture::new();
        let mut port = FakePort::default();
        let done = fixture.install(SettingsAction::New, &mut port).unwrap();
        assert_eq!(done.code, 0);
        let lines = done.lines.join("\n");
        assert!(
            lines.contains("transcribed by themselves from now on and at every logon"),
            "{lines}"
        );
        assert!(lines.contains("meeting-minutes-runner run"), "{lines}");
        assert!(lines.contains("run-one"), "{lines}");
        assert_eq!(Config::load(&fixture.layout.config_path).unwrap(), fixture.config);
        skill::check(&fixture.layout.skill_dir).unwrap();
        assert_eq!(
            fs::read(&fixture.layout.installed_program).unwrap(),
            fs::read(&fixture.layout.source_program).unwrap()
        );
        assert_eq!(
            fs::read(&fixture.layout.installed_watch).unwrap(),
            fs::read(&fixture.layout.source_watch).unwrap()
        );
        assert_eq!(
            port.registered.as_deref(),
            Some(fixture.layout.installed_watch.as_str())
        );
        assert!(port.running);
        assert_eq!(
            port.calls,
            vec![
                "register".to_string(),
                format!("start {}", fixture.layout.installed_watch)
            ]
        );
        assert!(platform::take_lock(&fixture.layout.runner_lock).unwrap().is_some());
    }

    #[test]
    fn install_and_uninstall_remove_leftover_programs_from_the_support_folder() {
        let fixture = Fixture::new();
        let leftover = fixture.tmp.path("support/meeting-minutes-runner-leftover-test.exe");
        fs::write(&leftover, b"old program").unwrap();
        let mut port = FakePort::default();
        fixture.install(SettingsAction::New, &mut port).unwrap();
        assert!(
            !Path::new(&leftover).exists(),
            "install did not remove the leftover from the support folder"
        );
        fs::write(&leftover, b"old program").unwrap();
        fixture.uninstall(&mut port).unwrap();
        assert!(
            !Path::new(&leftover).exists(),
            "uninstall did not remove the leftover from the support folder"
        );
    }

    #[test]
    fn a_second_installation_ends_the_running_watch_and_leaves_the_same_state() {
        let fixture = Fixture::new();
        let mut port = FakePort::default();
        fixture.install(SettingsAction::New, &mut port).unwrap();
        fs::write(&fixture.layout.source_watch, b"watch program v2").unwrap();
        port.calls.clear();
        let done = fixture.install(SettingsAction::Keep, &mut port).unwrap();
        assert_eq!(done.code, 0);
        assert!(done.lines.join("\n").contains("Keeping the settings"));
        assert_eq!(
            port.calls,
            vec![
                "end".to_string(),
                "register".to_string(),
                format!("start {}", fixture.layout.installed_watch)
            ]
        );
        assert!(port.running);
        assert_eq!(
            port.registered.as_deref(),
            Some(fixture.layout.installed_watch.as_str())
        );
        assert_eq!(fs::read(&fixture.layout.installed_watch).unwrap(), b"watch program v2");
        skill::check(&fixture.layout.skill_dir).unwrap();
    }

    #[test]
    fn installation_refuses_while_a_run_holds_the_lock_and_changes_nothing() {
        let fixture = Fixture::new();
        let runner_lock = platform::take_lock(&fixture.layout.runner_lock).unwrap().unwrap();
        let mut port = FakePort::default();
        let done = fixture.install(SettingsAction::New, &mut port).unwrap();
        assert_eq!(done.code, 1);
        let lines = done.lines.join("\n");
        assert!(lines.contains("recording is being worked on"), "{lines}");
        assert!(lines.contains("try again later"), "{lines}");
        assert!(!Path::new(&fixture.layout.config_path).exists());
        assert!(!Path::new(&fixture.layout.skill_dir).exists());
        assert!(!Path::new(&fixture.layout.installed_program).exists());
        assert!(!Path::new(&fixture.layout.installed_watch).exists());
        assert!(port.calls.is_empty());
        assert!(!port.running);
        assert_eq!(port.registered, None);
        drop(runner_lock);
    }

    #[test]
    fn installation_refuses_before_changing_anything_when_the_watch_program_is_missing() {
        let fixture = Fixture::new();
        fs::remove_file(&fixture.layout.source_watch).unwrap();
        let mut port = FakePort::default();
        let done = fixture.install(SettingsAction::New, &mut port).unwrap();
        assert_eq!(done.code, 2);
        let lines = done.lines.join("\n");
        assert!(lines.contains("Missing"), "{lines}");
        assert!(lines.contains("meeting-minutes-runner-watch.exe"), "{lines}");
        assert!(!Path::new(&fixture.layout.config_path).exists());
        assert!(!Path::new(&fixture.layout.skill_dir).exists());
        assert!(!Path::new(&fixture.layout.installed_program).exists());
        assert!(!Path::new(&fixture.layout.installed_watch).exists());
        assert!(!Path::new(&fixture.layout.runner_lock).exists());
        assert!(port.calls.is_empty());
    }

    #[test]
    fn installation_fails_without_changing_anything_when_the_watch_does_not_end_in_time() {
        let fixture = Fixture::new();
        let mut port = FakePort {
            running: true,
            fail_end: true,
            ..FakePort::default()
        };
        let error = match fixture.install(SettingsAction::New, &mut port) {
            Ok(_) => panic!("the installation should have failed"),
            Err(error) => error,
        };
        assert!(error.to_string().contains("did not end"), "{error}");
        assert!(!Path::new(&fixture.layout.config_path).exists());
        assert!(!Path::new(&fixture.layout.skill_dir).exists());
        assert!(!Path::new(&fixture.layout.installed_program).exists());
        assert!(!Path::new(&fixture.layout.installed_watch).exists());
        assert_eq!(port.registered, None);
        assert!(port.running);
        assert_eq!(port.calls, vec!["end".to_string()]);
    }

    #[test]
    fn uninstall_ends_the_watch_and_removes_the_logon_entry_both_programs_and_the_skill() {
        let fixture = Fixture::new();
        let mut port = FakePort::default();
        fixture.install(SettingsAction::New, &mut port).unwrap();
        let state = fixture.tmp.path("support/state.json");
        let log = fixture.tmp.path("support/logs/runner.log");
        let transcript = fixture.tmp.path("support/jobs/.processing-v1/rec/asr/transcript.json");
        fs::create_dir_all(Path::new(&transcript).parent().unwrap()).unwrap();
        fs::create_dir_all(Path::new(&log).parent().unwrap()).unwrap();
        fs::write(&state, b"{\"recordings\":{}}").unwrap();
        fs::write(&log, b"log line\n").unwrap();
        fs::write(&transcript, b"{\"version\":1}").unwrap();
        port.calls.clear();
        let done = fixture.uninstall(&mut port).unwrap();
        assert_eq!(done.code, 0);
        let lines = done.lines.join("\n");
        assert!(
            lines.contains("Settings, state, logs and transcripts are kept"),
            "{lines}"
        );
        assert_eq!(port.registered, None);
        assert!(!port.running);
        assert_eq!(port.calls, vec!["end".to_string(), "unregister".to_string()]);
        assert!(!Path::new(&fixture.layout.installed_program).exists());
        assert!(!Path::new(&fixture.layout.installed_watch).exists());
        assert!(!Path::new(&fixture.layout.skill_dir).exists());
        assert_eq!(fs::read(&state).unwrap(), b"{\"recordings\":{}}");
        assert_eq!(fs::read(&log).unwrap(), b"log line\n");
        assert_eq!(fs::read(&transcript).unwrap(), b"{\"version\":1}");
        assert!(Path::new(&fixture.layout.config_path).exists());
    }

    #[test]
    fn uninstall_of_nothing_succeeds_without_removing_anything() {
        let fixture = Fixture::new();
        let mut port = FakePort::default();
        let done = fixture.uninstall(&mut port).unwrap();
        assert_eq!(done.code, 0);
        assert!(done.lines.join("\n").contains("if they were there"));
        assert_eq!(port.calls, vec!["unregister".to_string()]);
        assert!(!port.running);
        assert_eq!(port.registered, None);
        assert!(!Path::new(&fixture.layout.installed_program).exists());
        assert!(!Path::new(&fixture.layout.installed_watch).exists());
        assert!(!Path::new(&fixture.layout.skill_dir).exists());
    }

    #[test]
    fn uninstall_refuses_while_a_run_holds_the_lock_and_changes_nothing() {
        let fixture = Fixture::new();
        let mut port = FakePort::default();
        fixture.install(SettingsAction::New, &mut port).unwrap();
        port.calls.clear();
        let runner_lock = platform::take_lock(&fixture.layout.runner_lock).unwrap().unwrap();
        let done = fixture.uninstall(&mut port).unwrap();
        assert_eq!(done.code, 1);
        assert!(done.lines.join("\n").contains("recording is being worked on"));
        assert!(port.calls.is_empty());
        assert!(port.running);
        assert!(Path::new(&fixture.layout.installed_program).exists());
        assert!(Path::new(&fixture.layout.installed_watch).exists());
        assert!(Path::new(&fixture.layout.skill_dir).exists());
        drop(runner_lock);
    }

    #[test]
    fn installation_without_autostart_stops_the_loop_removes_its_own_entry_and_starts_nothing() {
        let fixture = Fixture::new();
        let mut port = FakePort::default();
        fixture.install(SettingsAction::New, &mut port).unwrap();
        port.calls.clear();
        let done = fixture
            .install_without_autostart(SettingsAction::Keep, &mut port)
            .unwrap();
        assert_eq!(done.code, 0);
        let lines = done.lines.join("\n");
        assert!(lines.contains("Nothing starts automatically"), "{lines}");
        assert!(lines.contains("meeting-minutes-runner run"), "{lines}");
        assert!(lines.contains("run-one"), "{lines}");
        assert!(!lines.contains("transcribed by themselves"), "{lines}");
        assert_eq!(port.calls, vec!["end".to_string(), "unregister".to_string()]);
        assert!(!port.running);
        assert_eq!(port.registered, None);
        assert!(Path::new(&fixture.layout.installed_program).exists());
        assert!(Path::new(&fixture.layout.installed_watch).exists());
        skill::check(&fixture.layout.skill_dir).unwrap();
    }

    #[test]
    fn installation_without_autostart_leaves_another_programs_logon_entry_alone() {
        let fixture = Fixture::new();
        let other = r"C:\Other Program\watch.exe";
        let mut port = FakePort {
            registered: Some(other.into()),
            running: true,
            ..FakePort::default()
        };
        let done = fixture
            .install_without_autostart(SettingsAction::New, &mut port)
            .unwrap();
        assert_eq!(done.code, 0);
        let lines = done.lines.join("\n");
        assert!(lines.contains("Left the logon entry alone"), "{lines}");
        assert_eq!(port.registered.as_deref(), Some(other));
        assert!(!port.running);
        assert_eq!(port.calls, vec!["end".to_string(), "unregister".to_string()]);
    }

    #[test]
    fn existing_generate_true_is_written_as_false_with_the_transcription_only_message() {
        let fixture = Fixture::new();
        let mut config = fixture.config.clone();
        config.generate = true;
        let mut port = FakePort::default();
        let done = fixture
            .with_test(|| {
                install(
                    &config,
                    SettingsAction::DisableGenerate {
                        transcription_only: true,
                    },
                    &fixture.layout,
                    true,
                    &mut port,
                )
            })
            .unwrap();
        assert_eq!(done.code, 0);
        let lines = done.lines.join("\n");
        assert!(lines.contains("Changed \"generate\" to false"), "{lines}");
        assert!(lines.contains("--transcription-only"), "{lines}");
        assert!(!Config::load(&fixture.layout.config_path).unwrap().generate);
    }

    #[test]
    fn uninstall_leaves_another_programs_logon_entry_alone_and_says_so() {
        let fixture = Fixture::new();
        let mut port = FakePort::default();
        fixture.install(SettingsAction::New, &mut port).unwrap();
        let other = r"C:\Other Program\watch.exe";
        port.registered = Some(other.into());
        port.calls.clear();
        let done = fixture.uninstall(&mut port).unwrap();
        assert_eq!(done.code, 0);
        let lines = done.lines.join("\n");
        assert!(lines.contains("Left the logon entry alone"), "{lines}");
        assert_eq!(port.registered.as_deref(), Some(other));
        assert_eq!(port.calls, vec!["end".to_string(), "unregister".to_string()]);
        assert!(!Path::new(&fixture.layout.installed_program).exists());
        assert!(!Path::new(&fixture.layout.installed_watch).exists());
        assert!(!Path::new(&fixture.layout.skill_dir).exists());
    }
}
