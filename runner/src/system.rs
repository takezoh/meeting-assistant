//! The real [`System`]: the recordings folder, child processes, the queued stages and notifications.

use std::fs::{self, Metadata};
use std::io;
use std::path::Path;
use std::process::Command;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use serde_json::Value;

use crate::config::{self, Config, ProcessingConfig};
use crate::decide::{self, report_name};
use crate::error::{Context, Error, Result};
use crate::files;
use crate::log;
use crate::platform::TrashResult;
use crate::platform::{self, Directory, KeepAwake};
use crate::protocol::{RECORDINGS, RelativePath, Route, VerifiedArtifact};
use crate::runner::{AcceptedFiles, Outcome, PlacementOptions, ReportStatus, System};
use crate::skill;
use crate::stages::{self, Step, join};
use crate::state::{self, Delivery, Entries, Entry, FilesPlan, Placement, PlannedPlace, RecordingCopy};

pub struct HostSystem {
    pub(crate) config: Config,
    pub(crate) recordings: String,
    pub(crate) processing: ProcessingConfig,
    awake: KeepAwake,
}

impl HostSystem {
    pub fn new(mut config: Config, recordings: String) -> Result<HostSystem> {
        let recordings = config::resolve_root(&recordings)?;
        config.jobs_dir = config::resolve_root(&config.jobs_dir)?;
        Ok(HostSystem {
            processing: ProcessingConfig::for_recordings(&recordings),
            recordings,
            config,
            awake: KeepAwake::default(),
        })
    }

    pub fn set_processing(&mut self, processing: ProcessingConfig) {
        self.processing = processing;
    }

    pub fn config(&self) -> &Config {
        &self.config
    }

    fn path(&self, recording: &str) -> String {
        join(&self.recordings, recording)
    }

    /// The meeting-report skill that `install` put in place, refused when it is not the one this program carries.
    pub fn skill_dir(&self) -> Result<String> {
        let skill = platform::installed_skill();
        skill::check(&skill)?;
        Ok(skill)
    }

    /// A command with the platform environment the runner sets for its children.
    pub(crate) fn command(&self, program: &str) -> Command {
        let mut command = Command::new(program);
        platform::child_environment(&mut command, &self.config.claude);
        command
    }

    /// A job's logs, kept where stage 2 cannot write: the runner reads them back into messages.
    pub fn logs(&self, recording: &str) -> Result<String> {
        let logs = stages::job_dir(&join(&self.config.log_dir, "jobs"), recording);
        fs::create_dir_all(&logs).context(|| format!("making {logs}"))?;
        Ok(logs)
    }

    fn determinable_destination_route(&self, recording: &str, entry: &Entry) -> Result<Option<RelativePath>> {
        let options = self.processing.destination_options();
        let suffix_known = self.processing.generate.script.is_none();
        let suffix = if suffix_known {
            self.processing.generate_options().format.suffix()
        } else {
            ""
        };
        if let Some(pattern) = &options.path {
            if pattern.contains("{suffix}") && !suffix_known {
                return Ok(None);
            }
            let start = decide::recording_start(recording)
                .ok_or_else(|| Error::new("destination.settings.path: recording has no start time"))?;
            let app = entry.probe["meeting_assistant"]["app"]
                .as_str()
                .filter(|app| !app.trim().is_empty())
                .unwrap_or("unknown");
            let app = config::sanitize_destination_component(app);
            let year = format!("{:04}", start.year);
            let month = format!("{:02}", start.month);
            let day = format!("{:02}", start.day);
            let stem = recording.strip_suffix(".mp4").unwrap_or(recording);
            let tokens = config::DestinationTokens {
                year: &year,
                month: &month,
                day: &day,
                app: &app,
                stem,
                suffix,
            };
            let path = config::expand_destination_pattern(pattern, &tokens)
                .map_err(|error| Error::new(format!("destination.settings.path: {error}")))?;
            return Ok(Some(path));
        }
        if !suffix_known {
            return Ok(None);
        }
        let stem = recording.strip_suffix(".mp4").unwrap_or(recording);
        let mut name = format!("{stem}{suffix}");
        if name == recording {
            name = format!("{stem}.report.mp4");
        }
        if name.len() > 255 {
            name = format!("report{suffix}");
        }
        let path = RelativePath::new(name).map_err(|error| Error::new(format!("destination path: {error}")))?;
        config::validate_expanded_destination_path(&path)?;
        Ok(Some(path))
    }

    fn check_destination_before_generation(&self, recording: &str, entry: &Entry) -> Result<Outcome<()>> {
        if self.processing.destination.script.is_some() {
            // A custom selector may need the generated artifact before it can choose a route.
            return Ok(Outcome::Done(()));
        }
        let options = self.processing.destination_options();
        let route = if self.processing.destination.settings.is_empty() {
            None
        } else {
            self.determinable_destination_route(recording, entry)?
        };
        let root = match self.resolve_destination(&options.destination)? {
            Outcome::Done(root) => root,
            Outcome::Waiting(reason) => return Ok(Outcome::Waiting(reason)),
            Outcome::Failed { reason, will_repeat } => return Ok(Outcome::Failed { reason, will_repeat }),
            Outcome::Stopped => return Ok(Outcome::Stopped),
        };
        let Some(route) = route else {
            return Ok(Outcome::Done(()));
        };
        let directory = match Directory::open(Path::new(&root)) {
            Ok(directory) => directory,
            Err(error) => {
                return Ok(Outcome::Waiting(format!(
                    "destination {root} is not available: {error}"
                )));
            }
        };
        match directory.has_regular_file(&route) {
            Ok(false) => {}
            Ok(true) => {
                return Err(Error::new(format!(
                    "destination target {} already exists",
                    join(&root, route.as_str())
                )));
            }
            Err(error) => {
                return Err(Error::new(format!(
                    "destination target {} is not usable: {error}",
                    join(&root, route.as_str())
                )));
            }
        }
        if options.copy_recording {
            let copy = crate::runner::recording_copy_path(recording, &route)?;
            if !crate::runner::copy_is_original(&root, &copy, &self.recordings, recording) {
                let same_target = if cfg!(any(target_os = "macos", windows)) {
                    route.as_str().eq_ignore_ascii_case(copy.as_str())
                } else {
                    route.as_str() == copy.as_str()
                };
                if same_target {
                    return Err(Error::new(format!(
                        "destination target {} and recording copy target {} are the same path",
                        join(&root, route.as_str()),
                        join(&root, copy.as_str())
                    )));
                }
                match directory.has_regular_file(&copy) {
                    Ok(false) => {}
                    Ok(true) => {
                        return Err(Error::new(format!(
                            "recording copy target {} already exists",
                            join(&root, copy.as_str())
                        )));
                    }
                    Err(error) => {
                        return Err(Error::new(format!(
                            "recording copy target {} is not usable: {error}",
                            join(&root, copy.as_str())
                        )));
                    }
                }
            }
        }
        Ok(Outcome::Done(()))
    }

    pub(crate) fn run_step(
        &self,
        job: &str,
        logs: &str,
        step: &Step,
        should_stop: &dyn Fn() -> bool,
    ) -> Result<Option<Outcome>> {
        let tmp = files::make_temp_dir(job, ".tmp-")?;
        let result = self.run_step_in(job, logs, step, should_stop, &tmp);
        let _ = fs::remove_dir_all(&tmp);
        result
    }

    pub(crate) fn run_step_in(
        &self,
        job: &str,
        logs: &str,
        step: &Step,
        should_stop: &dyn Fn() -> bool,
        tmp: &str,
    ) -> Result<Option<Outcome>> {
        let log_file = join(logs, &format!("stage1-{}.log", step.name.replace(' ', "-")));
        let command: Vec<String> = step.command.iter().map(|part| part.replace(stages::TMP, tmp)).collect();
        log::info(format!("run: {}", command.join(" ")));
        let mut process = self.command(&command[0]);
        process.args(&command[1..]).current_dir(job);
        let Some(done) = platform::run(process, b"", Duration::from_secs(30 * 60), should_stop, false)? else {
            return Ok(Some(Outcome::Stopped));
        };
        fs::write(&log_file, &done.stderr)?;
        if done.code != 0 {
            let reason = format!("{} exited with {}: {}", step.name, done.code, tail(&log_file, 12));
            return Ok(Some(failure(reason)));
        }
        for output in &step.outputs {
            let produced = join(tmp, output);
            if !Path::new(&produced).exists() {
                return Ok(Some(failure(format!("{} did not write {output}", step.name))));
            }
            files::replace(&produced, &join(job, output))?;
        }
        Ok(None)
    }
}

fn failure(reason: String) -> Outcome {
    Outcome::Failed {
        reason,
        will_repeat: false,
    }
}

impl System for HostSystem {
    fn recordings(&self) -> Result<Vec<String>> {
        let folder = &self.recordings;
        let entries = match fs::read_dir(folder) {
            Ok(entries) => entries,
            Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(Vec::new()),
            Err(error) => return Err(Error::new(format!("reading {folder}: {error}"))),
        };
        let mut names: Vec<String> = entries
            .filter_map(|entry| entry.ok()?.file_name().into_string().ok())
            .filter(|name| name.ends_with(".mp4") && !name.starts_with('.'))
            .collect();
        names.sort();
        Ok(names)
    }

    fn adjacent_report(&self, recording: &str) -> Result<bool> {
        let path = RelativePath::new(report_name(recording))?;
        Directory::open(Path::new(&self.recordings))?.has_regular_file(&path)
    }

    fn recordings_root(&self) -> &str {
        &self.recordings
    }

    fn bundled_default_output(&self) -> bool {
        let destination_options = self.processing.destination_options();
        self.processing.generate.script.is_none()
            && self.processing.generate.settings.is_empty()
            && self.processing.destination.script.is_none()
            && destination_options.destination == RECORDINGS
            && destination_options.path.is_none()
    }

    fn resolve_destination(&self, destination: &str) -> Result<Outcome<String>> {
        let configured = match self.processing.root(destination) {
            Ok(root) => root,
            Err(error) => return Ok(Outcome::Waiting(error.to_string())),
        };
        let root = match config::resolve_root(configured) {
            Ok(root) => root,
            Err(error) => {
                return Ok(Outcome::Waiting(format!(
                    "destination {destination:?} cannot be resolved: {error}"
                )));
            }
        };
        match Directory::open(Path::new(&root)) {
            Ok(_) => Ok(Outcome::Done(root)),
            Err(error) => Ok(Outcome::Waiting(format!(
                "destination {destination:?} is not available at {root}: {error}"
            ))),
        }
    }

    fn completion_status(&self, root: &str, path: &RelativePath) -> ReportStatus {
        let directory = match Directory::open(Path::new(root)) {
            Ok(directory) => directory,
            Err(_) => return ReportStatus::Unavailable,
        };
        match directory.has_regular_file(path) {
            Ok(true) => ReportStatus::Placed,
            Ok(false) => ReportStatus::Missing,
            Err(_) => ReportStatus::Unavailable,
        }
    }

    fn cached_stage1(&self, recording: &str) -> bool {
        self.has_cached_stage1(recording)
    }

    fn preflight_destination(&self, recording: &str, entry: &Entry) -> Result<Outcome<()>> {
        self.check_destination_before_generation(recording, entry)
    }

    fn local_time(&self) -> String {
        platform::local_now().0.to_string()
    }

    fn stat(&self, recording: &str) -> Result<(u64, f64)> {
        let file =
            Directory::open(Path::new(&self.recordings))?.trusted_input(&RelativePath::new(recording)?, u64::MAX)?;
        let metadata = file.metadata()?;
        Ok((metadata.len(), platform::mtime(&metadata)))
    }

    fn probe(&self, recording: &str) -> Result<Value> {
        let script = join(&join(&self.skill_dir()?, "scripts"), "probe.py");
        let mut command = self.command(&self.config.venv_python);
        command
            .args(platform::PYTHON_FLAGS)
            .arg(&script)
            .arg(self.path(recording));
        let finished =
            platform::run(command, b"", Duration::from_secs(120), &|| false, false)?.expect("probe does not pause");
        if finished.code != 0 {
            return Err(Error::new(format!(
                "probe.py exited with {}: {}",
                finished.code,
                last_lines(&String::from_utf8_lossy(&finished.stderr), 5)
            )));
        }
        serde_json::from_slice(&finished.stdout).context(|| "reading probe.py's output".into())
    }

    fn in_progress_mtimes(&self) -> Result<Vec<f64>> {
        let folder = join(&self.recordings, "in-progress");
        let entries = match fs::read_dir(&folder) {
            Ok(entries) => entries,
            Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(Vec::new()),
            Err(error) => return Err(Error::new(format!("reading {folder}: {error}"))),
        };
        Ok(entries
            .filter_map(|entry| fs::metadata(entry.ok()?.path()).ok())
            .filter(Metadata::is_file)
            .map(|metadata| platform::mtime(&metadata))
            .collect())
    }

    fn now(&self) -> f64 {
        SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap_or_default()
            .as_secs_f64()
    }

    fn run_stage1(&self, recording: &str, entry: &Entry, should_stop: &dyn Fn() -> bool) -> Result<Outcome> {
        self.transcribe(recording, entry, should_stop)
    }

    fn run_stage2(&self, recording: &str, entry: &Entry) -> Result<Outcome<VerifiedArtifact>> {
        self.generate(recording, entry)
    }

    fn choose_destination(
        &self,
        recording: &str,
        entry: &Entry,
        artifact: &VerifiedArtifact,
    ) -> Result<Outcome<Route>> {
        self.destination(recording, entry, artifact)
    }

    fn placement_options(&self) -> PlacementOptions {
        if self.processing.destination.script.is_some() {
            PlacementOptions::default()
        } else {
            let options = self.processing.destination_options();
            PlacementOptions {
                make_parents: options.path.is_some(),
                copy_recording: options.copy_recording,
            }
        }
    }

    fn place_artifact(
        &self,
        recording: &str,
        entry: &Entry,
        artifact: &VerifiedArtifact,
        route: &Route,
        placement: &Placement,
    ) -> Result<Outcome<String>> {
        self.publish(recording, entry, artifact, route, placement)
    }

    fn place_copy(
        &self,
        recording: &str,
        entry: &Entry,
        artifact: &VerifiedArtifact,
        copy: &RecordingCopy,
        placement: &Placement,
    ) -> Result<Outcome<String>> {
        self.publish_copy(recording, entry, artifact, copy, placement)
    }

    fn clean_placement(
        &self,
        artifact: &VerifiedArtifact,
        route: &Route,
        placement: &Placement,
        sealed: bool,
    ) -> Result<()> {
        self.clear_placement_files(artifact, route, placement, sealed)
    }

    fn clean_job_residue(&self, recording: &str, keep: Option<&VerifiedArtifact>) -> Result<()> {
        self.clear_job_residue(recording, keep)
    }

    fn files_configured(&self) -> bool {
        self.files_configured()
    }

    fn run_files(
        &self,
        recording: &str,
        entry: &Entry,
        delivery: &Delivery,
        should_stop: &dyn Fn() -> bool,
    ) -> Result<Outcome<AcceptedFiles>> {
        self.run_files(recording, entry, delivery, should_stop)
    }

    fn place_files_input(
        &self,
        recording: &str,
        entry: &Entry,
        artifact: &VerifiedArtifact,
        plan: &FilesPlan,
        index: usize,
        action: &PlannedPlace,
    ) -> Result<Outcome<()>> {
        self.place_files_input(recording, entry, artifact, plan, index, action)
    }

    fn clean_files_receipt(
        &self,
        artifact: &VerifiedArtifact,
        action: &PlannedPlace,
        index: usize,
        sealed: bool,
    ) -> Result<()> {
        self.clean_files_receipt(artifact, action, index, sealed)
    }

    fn trash_recording(&self, recording: &str, entry: &Entry, plan: &FilesPlan, requested_sha256: &str) -> TrashResult {
        self.trash_recording(recording, entry, plan, requested_sha256)
    }

    fn clean_up(&self, recording: &str) -> Result<()> {
        for job in [
            self.processing_job_path(recording)?,
            stages::job_dir(&self.config.jobs_dir, recording),
        ] {
            match fs::symlink_metadata(&job) {
                Err(error) if error.kind() == io::ErrorKind::NotFound => continue,
                result => {
                    result.context(|| format!("reading {job}"))?;
                }
            }
            let job = Path::new(&job);
            Directory::open(job)?;
            let names: Vec<_> = fs::read_dir(job)?
                .filter_map(|entry| entry.ok()?.file_name().into_string().ok())
                .collect();
            for name in stages::heavy_files(&names) {
                let path = job.join(&name);
                fs::remove_file(&path).context(|| format!("removing {}", path.display()))?;
            }
            let _ = fs::remove_dir_all(job.join("tmp"));
        }
        Ok(())
    }

    fn discard_job(&self, recording: &str) -> Result<()> {
        for job in [
            self.processing_job_path(recording)?,
            stages::job_dir(&self.config.jobs_dir, recording),
        ] {
            if let Some(parent) = Path::new(&job).parent()
                && fs::symlink_metadata(parent).is_ok()
            {
                Directory::open(parent)?;
            }
            files::discard(&job)?;
        }
        Ok(())
    }

    fn keep_awake(&self) {
        platform::keep_awake(&self.awake);
    }

    fn notify(&self, title: &str, message: &str) {
        if !self.config.notify {
            return;
        }
        platform::notify(title, message);
    }

    fn load_state(&self) -> Result<Entries> {
        let path = &self.config.state_file;
        match fs::read_to_string(path) {
            Ok(text) => state::parse(&text).context(|| path.clone()),
            Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(Entries::new()),
            Err(error) => Err(Error::new(format!("reading {path}: {error}"))),
        }
    }

    fn save_state(&self, entries: &Entries) -> Result<()> {
        files::write_atomically(&self.config.state_file, &state::render(entries))
    }
}

/// The last lines of a file, joined with ` | `, for a message.
pub fn tail(path: &str, lines: usize) -> String {
    match fs::read(path) {
        Ok(bytes) => last_lines(&String::from_utf8_lossy(&bytes), lines),
        Err(_) => String::new(),
    }
}

fn last_lines(text: &str, lines: usize) -> String {
    let all: Vec<&str> = text.trim().lines().collect();
    all[all.len().saturating_sub(lines)..].join(" | ")
}
