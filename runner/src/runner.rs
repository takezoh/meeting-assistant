//! The runner's procedure: recover, look at the folder, run one stage at a time, look again.
//!
//! It acts only through [`System`], so tests drive it with a fake. The rules are in
//! docs/adr/adr-20261129-derive-the-queue-from-the-recordings-folder.md.

use std::collections::BTreeSet;

use serde_json::Value;

use crate::decide::{self, Next, Probe, Stage, Waiting};
use crate::error::{Error, Result};
use crate::log;
use crate::platform::TrashResult;
use crate::protocol::{RECORDINGS, RelativePath, Route, VerifiedArtifact};
use crate::state::{
    self, Completion, Delivery, Entries, Entry, FilesPhase, FilesPlan, FilesWork, Placement, PlannedFilesAction,
    PlannedPlace, RecordingCopy, Status,
};
use crate::time::LocalTime;

/// What the files stage accepted: the validated action plan and upload records.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AcceptedFiles {
    pub plan: FilesPlan,
    pub uploaded_urls: Vec<String>,
}

/// How a stage ended.
#[derive(Debug, Clone, PartialEq)]
pub enum Outcome<T = String> {
    Done(T),
    /// Stage 1 stopped because a recording started.
    Stopped,
    /// The destination root is not available now. No attempt is used and the work waits for a later run.
    Waiting(String),
    /// It failed. `will_repeat` marks a failure that would repeat if tried again, such as running out of budget.
    Failed {
        reason: String,
        will_repeat: bool,
    },
}

/// What the recorded location of a finished report says now.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ReportStatus {
    Placed,
    Missing,
    Unavailable,
}

impl ReportStatus {
    pub fn label(self) -> &'static str {
        match self {
            ReportStatus::Placed => "report placed",
            ReportStatus::Missing => "report missing",
            ReportStatus::Unavailable => "report location unavailable",
        }
    }
}

/// A named recording and whether the person explicitly asked to make its finished minutes again.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct NamedRun {
    pub name: String,
    pub redo: bool,
}

/// The destination options that affect a report and its recording copy once a route is chosen.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct PlacementOptions {
    pub make_parents: bool,
    pub copy_recording: bool,
}

/// The copy of the recording beside a report, under the report's parent and with the recording's basename.
pub(crate) fn recording_copy_path(recording: &str, report: &RelativePath) -> Result<RelativePath> {
    let leaf = RelativePath::new(recording)?;
    if leaf.filename() != recording {
        return Err(Error::new("expected a single filename"));
    }
    let path = match report.as_str().rsplit_once('/') {
        Some((parent, _)) => format!("{parent}/{recording}"),
        None => recording.to_string(),
    };
    RelativePath::new(path)
}

/// Whether a planned recording copy is the original recording itself, which is already in place.
pub(crate) fn copy_is_original(root: &str, copy: &RelativePath, recordings_root: &str, recording: &str) -> bool {
    let same_root = if cfg!(any(target_os = "macos", windows)) {
        root.eq_ignore_ascii_case(recordings_root)
    } else {
        root == recordings_root
    };
    let same_name = if cfg!(any(target_os = "macos", windows)) {
        copy.as_str().eq_ignore_ascii_case(recording)
    } else {
        copy.as_str() == recording
    };
    same_root && same_name
}

/// The report's state at its recorded physical root, not at any current destination mapping.
pub fn report_status<S: System + ?Sized>(system: &S, completion: &Completion) -> ReportStatus {
    match completion.root.as_deref() {
        Some(root) => system.completion_status(root, &completion.path),
        None => ReportStatus::Unavailable,
    }
}

/// Everything the runner reads or changes outside itself.
pub trait System {
    /// The `.mp4` files in the recordings folder, by name.
    fn recordings(&self) -> Result<Vec<String>>;
    /// Whether the adjacent HTML is a regular file. An error means the location is invalid or unreadable.
    fn adjacent_report(&self, recording: &str) -> Result<bool>;
    /// The resolved current recordings folder.
    fn recordings_root(&self) -> &str;
    /// Whether current settings use the bundled destination and generation with their stock HTML output.
    fn bundled_default_output(&self) -> bool;
    /// Resolves and probes a destination root. Waiting means the ID or root is not available now.
    fn resolve_destination(&self, destination: &str) -> Result<Outcome<String>>;
    /// Checks a report path below a stored physical root.
    fn completion_status(&self, root: &str, path: &RelativePath) -> ReportStatus;
    /// Whether safe cached stage 1 outputs are present in the job folder.
    fn cached_stage1(&self, recording: &str) -> bool;
    /// Destination options that affect placement, such as making folders below the root and copying the recording.
    fn placement_options(&self) -> PlacementOptions;
    /// Checks a destination root, and a known target, before generation.
    fn preflight_destination(&self, recording: &str, entry: &Entry) -> Result<Outcome<()>>;
    /// The recording's size and modification time.
    fn stat(&self, recording: &str) -> Result<(u64, f64)>;
    /// probe.py's output for the recording.
    fn probe(&self, recording: &str) -> Result<Value>;
    /// When each file in the in-progress folder was last written.
    fn in_progress_mtimes(&self) -> Result<Vec<f64>>;
    fn now(&self) -> f64;
    /// An ISO local timestamp for a new completion record.
    fn local_time(&self) -> String;
    fn run_stage1(&self, recording: &str, entry: &Entry, should_stop: &dyn Fn() -> bool) -> Result<Outcome>;
    fn run_stage2(&self, recording: &str, entry: &Entry) -> Result<Outcome<VerifiedArtifact>>;
    fn choose_destination(&self, recording: &str, entry: &Entry, artifact: &VerifiedArtifact)
    -> Result<Outcome<Route>>;
    /// Places only the previously verified artifact at the pinned physical root.
    fn place_artifact(
        &self,
        recording: &str,
        entry: &Entry,
        artifact: &VerifiedArtifact,
        route: &Route,
        placement: &Placement,
    ) -> Result<Outcome<String>>;
    /// Places the recording copy planned beside the report.
    fn place_copy(
        &self,
        recording: &str,
        entry: &Entry,
        artifact: &VerifiedArtifact,
        copy: &RecordingCopy,
        placement: &Placement,
    ) -> Result<Outcome<String>>;
    fn clean_placement(
        &self,
        artifact: &VerifiedArtifact,
        route: &Route,
        placement: &Placement,
        sealed: bool,
    ) -> Result<()>;
    fn clean_job_residue(&self, recording: &str, keep: Option<&VerifiedArtifact>) -> Result<()>;
    /// Whether the files stage is configured now: a replacement script or bundled settings.
    fn files_configured(&self) -> bool;
    /// Stages the files inputs, runs the script and returns its validated plan and upload URLs. It stops, with
    /// `Outcome::Stopped`, when `should_stop` says a recording has started.
    fn run_files(
        &self,
        recording: &str,
        entry: &Entry,
        delivery: &Delivery,
        should_stop: &dyn Fn() -> bool,
    ) -> Result<Outcome<AcceptedFiles>>;
    /// Places one planned files input, using the stable receipt for its apply index.
    fn place_files_input(
        &self,
        recording: &str,
        entry: &Entry,
        artifact: &VerifiedArtifact,
        plan: &FilesPlan,
        index: usize,
        action: &PlannedPlace,
    ) -> Result<Outcome<()>>;
    fn clean_files_receipt(
        &self,
        artifact: &VerifiedArtifact,
        action: &PlannedPlace,
        index: usize,
        sealed: bool,
    ) -> Result<()>;
    fn trash_recording(&self, recording: &str, entry: &Entry, plan: &FilesPlan, requested_sha256: &str) -> TrashResult;

    fn clean_up(&self, recording: &str) -> Result<()>;
    /// Removes the recording's job folder and everything in it.
    fn discard_job(&self, recording: &str) -> Result<()>;
    /// Keeps the machine from sleeping while this runner works.
    fn keep_awake(&self);
    fn notify(&self, title: &str, message: &str);
    fn load_state(&self) -> Result<Entries>;
    fn save_state(&self, entries: &Entries) -> Result<()>;
}

#[derive(Debug, Clone, PartialEq)]
pub struct Rules {
    pub apps: Vec<String>,
    pub min_seconds: f64,
    pub since: LocalTime,
    pub max_attempts: u32,
    pub recording_threshold_sec: f64,
    pub generate: bool,
}

pub fn probe_of(data: &Value) -> Probe {
    Probe {
        app: data["meeting_assistant"]["app"].as_str().map(String::from),
        audio_tracks: data["audio_tracks"].as_array().map_or(0, Vec::len),
        duration_sec: data["duration_sec"].as_f64().unwrap_or(0.0),
    }
}

/// Whether a recording is being made. When the in-progress folder cannot be read, it is assumed that one is,
/// so that stage 1 does not take the GPU from it.
fn is_recording<S: System + ?Sized>(system: &S, threshold_sec: f64) -> bool {
    match system.in_progress_mtimes() {
        Ok(mtimes) => decide::recording_in_progress(&mtimes, system.now(), threshold_sec),
        Err(error) => {
            log::warn(format!(
                "cannot tell whether a recording is being made, so assuming one is: {error}"
            ));
            true
        }
    }
}

pub struct Runner<'a, S: System> {
    system: &'a S,
    rules: Rules,
    /// With a name, the runner considers that one recording and ignores the cutoff for it.
    only: Option<NamedRun>,
    pub entries: Entries,
    /// Failed or waiting in this run; a later run retries them.
    failed_now: BTreeSet<String>,
    present: BTreeSet<String>,
}

impl<'a, S: System> Runner<'a, S> {
    pub fn new(system: &'a S, rules: Rules, only: Option<NamedRun>) -> Self {
        Runner {
            system,
            rules,
            only,
            entries: Entries::new(),
            failed_now: BTreeSet::new(),
            present: BTreeSet::new(),
        }
    }

    fn recording(&self) -> bool {
        is_recording(self.system, self.rules.recording_threshold_sec)
    }

    fn save(&self) -> Result<()> {
        self.system.save_state(&self.entries)
    }

    fn named(&self, name: &str) -> bool {
        self.only.as_ref().is_some_and(|only| only.name == name)
    }

    fn only_name(&self) -> Option<&str> {
        self.only.as_ref().map(|only| only.name.as_str())
    }

    /// One run, holding the lock: returns why it finished.
    pub fn run(&mut self) -> Result<String> {
        self.entries = self.system.load_state()?;
        let system = self.system;
        // Finished legacy minutes and entries whose report cannot be checked take precedence over migration.
        let migrated = state::migrate_named_only(&mut self.entries, |name| {
            matches!(system.adjacent_report(name), Ok(false))
        });
        if !migrated.is_empty() {
            for name in &migrated {
                log::info(format!("{name}: waits for run-one"));
            }
            self.save()?;
        }
        if let Some(redo) = self
            .only
            .as_ref()
            .filter(|only| only.redo)
            .map(|only| only.name.clone())
        {
            self.accept_redo(&redo)?;
        }
        self.recover()?;
        self.recover_files()?;
        if self.recording() && !self.minutes_wait() {
            return Ok("a recording is being made and no minutes wait".into());
        }
        self.scan()?;
        let mut awake = false;
        loop {
            match decide::next_step(&self.waiting(), self.recording()) {
                Next::Finish(reason) => return Ok(reason),
                Next::Run { stage, name } => {
                    if !awake {
                        self.system.keep_awake();
                        awake = true;
                    }
                    self.run_step(stage, &name)?;
                }
            }
        }
    }

    fn plan_placement(system: &S, name: &str, route: &Route, root: String) -> Result<Placement> {
        let options = system.placement_options();
        let copy = if options.copy_recording {
            let path = recording_copy_path(name, &route.path)?;
            if copy_is_original(&root, &path, system.recordings_root(), name) {
                None
            } else {
                Some(RecordingCopy { path, placed: false })
            }
        } else {
            None
        };
        Ok(Placement {
            root,
            make_parents: options.make_parents,
            copy,
        })
    }

    fn has_pending_copy(entry: &Entry) -> bool {
        entry.completed.is_some()
            && entry
                .delivery
                .as_ref()
                .and_then(|delivery| delivery.placement.as_ref())
                .and_then(|placement| placement.copy.as_ref())
                .is_some_and(|copy| !copy.placed)
    }

    fn has_pending_files(entry: &Entry) -> bool {
        entry
            .files
            .as_ref()
            .is_some_and(|work| !matches!(work.phase, FilesPhase::Finished { .. }))
    }

    fn resuming_files_alone(entry: &Entry) -> bool {
        Self::has_pending_files(entry) && !Self::has_pending_copy(entry) && entry.published_delivery().is_some()
    }

    /// Only enabled generation, with an automatic entry or an explicitly named matching entry, may start stage 2.
    fn may_start_generation(&self, name: &str, entry: &Entry) -> bool {
        self.rules.generate && (!entry.named_only() || self.named(name))
    }

    /// Generation and delivery may run while a recording is being made.
    fn minutes_wait(&self) -> bool {
        self.entries.iter().any(|(name, entry)| {
            // Files work does not count: it waits while a recording is being made.
            if Self::has_pending_copy(entry) {
                return true;
            }
            let waits = match entry.status {
                Status::Minutes if self.may_start_generation(name, entry) => {
                    if entry.completed.is_some() {
                        self.recreation_ready(name, entry)
                    } else {
                        !self.has_adjacent_report(name, entry)
                    }
                }
                Status::Destination => true,
                _ => false,
            };
            waits && (entry.completed.is_some() || !self.has_adjacent_report(name, entry))
        })
    }

    fn has_adjacent_report(&self, name: &str, entry: &Entry) -> bool {
        // A persisted route may have published the file before an interruption. Complete the placement first.
        let publishing = entry.status == Status::Destination
            && entry.delivery.as_ref().is_some_and(|delivery| delivery.route.is_some());
        !publishing && !matches!(self.system.adjacent_report(name), Ok(false))
    }

    fn adjacent_state(&self, name: &str) -> Option<bool> {
        match self.system.adjacent_report(name) {
            Ok(present) => Some(present),
            Err(error) => {
                log::warn(format!("{name}: could not check its adjacent report: {error}"));
                None
            }
        }
    }

    fn adjacent_completion(&self, name: &str) -> Completion {
        Completion {
            destination: RECORDINGS.into(),
            root: Some(self.system.recordings_root().to_string()),
            path: RelativePath::new(decide::report_name(name)).expect("a report file name is safe"),
            at: Some(self.system.local_time()),
        }
    }

    fn legacy_completion(&self, name: &str, entry: &Entry) -> Option<Completion> {
        if entry.completed.is_some() {
            return None;
        }
        match (&entry.placed, entry.status) {
            (Some(route), Status::Done | Status::Minutes) => {
                let root = match self.system.resolve_destination(&route.destination) {
                    Ok(Outcome::Done(root)) => Some(root),
                    _ => None,
                };
                Some(Completion {
                    destination: route.destination.clone(),
                    root,
                    path: route.path.clone(),
                    at: None,
                })
            }
            (None, Status::Done) => Some(Completion {
                destination: RECORDINGS.into(),
                root: None,
                path: RelativePath::new(decide::report_name(name)).expect("a report file name is safe"),
                at: None,
            }),
            _ => None,
        }
    }

    fn upgrade_legacy(&self, name: &str, existing: &Entry, completion: Completion) -> Entry {
        let mut upgraded = existing.clone();
        if existing.placed.is_some() {
            let adjacent =
                completion.destination == RECORDINGS && completion.path.as_str() == decide::report_name(name);
            if adjacent {
                upgraded.status = Status::Minutes;
                upgraded.placed = None;
            } else {
                upgraded.status = Status::Done;
            }
        }
        upgraded.completed = Some(completion);
        upgraded
    }

    fn usable_probe(probe: &Value) -> bool {
        probe["duration_sec"].as_f64().is_some()
    }

    /// The recorded completion is an adjacent report at the untouched default place, and current settings are stock.
    fn default_recreation_candidate(&self, name: &str, entry: &Entry) -> bool {
        let Some(completion) = &entry.completed else {
            return false;
        };
        self.rules.generate
            && completion.destination == RECORDINGS
            && completion.path.as_str() == decide::report_name(name)
            && completion.root.as_deref() == Some(self.system.recordings_root())
            && self.system.bundled_default_output()
    }

    fn recreation_ready(&self, name: &str, entry: &Entry) -> bool {
        self.default_recreation_candidate(name, entry)
            && matches!(self.adjacent_state(name), Some(false))
            && Self::usable_probe(&entry.probe)
            && self.system.cached_stage1(name)
    }

    fn recover(&mut self) -> Result<()> {
        let interrupted: Vec<String> = self
            .entries
            .iter()
            .filter(|(_, entry)| entry.running.is_some())
            .map(|(name, _)| name.clone())
            .collect();
        for name in &interrupted {
            let entry = state::recovered(&self.entries[name], self.rules.max_attempts);
            if entry.attempts > self.entries[name].attempts {
                log::warn(format!("{name}: {}", entry.reason));
            } else {
                log::info(format!("{name}: resuming publication"));
            }
            self.entries.insert(name.clone(), entry);
            self.announce_if_held(name);
        }
        if !interrupted.is_empty() {
            self.save()?;
        }
        Ok(())
    }

    fn recover_files(&mut self) -> Result<()> {
        let mut changed = false;
        let names: Vec<String> = self.entries.keys().cloned().collect();
        for name in names {
            if self.only_name().is_some_and(|only| only != name) || decide::recording_start(&name).is_none() {
                continue;
            }
            let needs_placement = self
                .entries
                .get(&name)
                .and_then(|entry| entry.delivery.as_ref())
                .is_some_and(|delivery| delivery.route.is_some() && delivery.placement.is_none());
            if needs_placement {
                let route = self
                    .entries
                    .get(&name)
                    .and_then(|entry| entry.delivery.as_ref())
                    .and_then(|delivery| delivery.route.as_ref())
                    .cloned()
                    .expect("checked a saved route");
                match self.system.resolve_destination(&route.destination) {
                    Ok(Outcome::Done(root)) => match Self::plan_placement(self.system, &name, &route, root) {
                        Ok(placement) => {
                            if let Some(delivery) =
                                self.entries.get_mut(&name).and_then(|entry| entry.delivery.as_mut())
                            {
                                delivery.placement = Some(placement);
                            }
                            changed = true;
                        }
                        Err(error) => {
                            log::warn(format!("{name}: could not plan its placement: {error}"));
                        }
                    },
                    Ok(Outcome::Waiting(reason)) => {
                        log::warn(format!("{name}: waiting to pin its destination root: {reason}"));
                    }
                    Ok(Outcome::Failed { reason, .. }) => {
                        log::warn(format!("{name}: could not resolve its destination root: {reason}"));
                    }
                    Ok(Outcome::Stopped) => {}
                    Err(error) => {
                        log::warn(format!("{name}: could not resolve its destination root: {error}"));
                    }
                }
            }
            if self.entries.get(&name).is_some_and(Self::has_pending_copy) {
                let delivery = self.entries.get(&name).and_then(|entry| entry.delivery.clone());
                if let Some(delivery) = &delivery
                    && let (Some(route), Some(placement)) = (&delivery.route, &delivery.placement)
                    && let Err(error) = self.system.clean_placement(&delivery.artifact, route, placement, false)
                {
                    log::warn(format!("{name}: could not remove temporary placement copies: {error}"));
                }
                if let Err(error) = self
                    .system
                    .clean_job_residue(&name, delivery.as_ref().map(|delivery| &delivery.artifact))
                {
                    log::warn(format!("{name}: could not remove stale job files: {error}"));
                }
                continue;
            }
            let published = self
                .entries
                .get(&name)
                .and_then(|entry| entry.published_delivery().cloned());
            if let Some(delivery) = published {
                if self.entries.get(&name).is_some_and(Self::has_pending_files) {
                    if let Err(error) = self.system.clean_job_residue(&name, Some(&delivery.artifact)) {
                        log::warn(format!("{name}: could not remove stale job files: {error}"));
                    }
                    if let Some(FilesPhase::Apply { plan, next }) = self
                        .entries
                        .get(&name)
                        .and_then(|entry| entry.files.as_ref())
                        .map(|work| &work.phase)
                        && let Some(PlannedFilesAction::Place(place)) = plan.actions.get(*next)
                        && let Err(error) = self.system.clean_files_receipt(&delivery.artifact, place, *next, false)
                    {
                        log::warn(format!(
                            "{name}: could not remove temporary files placement copy: {error}"
                        ));
                    }
                    continue;
                }
                if delivery.placement.is_none() {
                    log::warn(format!(
                        "{name}: cannot clean up after placement until its destination is available"
                    ));
                    continue;
                }
                if Self::finish_placement(self.system, &name, &delivery) {
                    if let Some(entry) = self.entries.get_mut(&name) {
                        entry.delivery = None;
                    }
                    changed = true;
                }
                continue;
            }
            let delivery = self.entries.get(&name).and_then(|entry| entry.delivery.clone());
            if let Some(delivery) = &delivery
                && let (Some(route), Some(placement)) = (&delivery.route, &delivery.placement)
                && let Err(error) = self.system.clean_placement(&delivery.artifact, route, placement, false)
            {
                log::warn(format!(
                    "{name}: could not remove the temporary placement copy: {error}"
                ));
            }
            if let Err(error) = self
                .system
                .clean_job_residue(&name, delivery.as_ref().map(|d| &d.artifact))
            {
                log::warn(format!("{name}: could not remove stale job files: {error}"));
            }
        }
        if changed {
            self.save()?;
        }
        Ok(())
    }

    /// Adds the recordings that started since the cutoff and have no report, probing each new file once.
    ///
    /// A recording that is new or has changed starts stage 1 from an empty job folder. Stage 1 runs unconfined and
    /// skips the steps whose outputs exist, so it must never start on what an earlier stage 2 left there, nor on
    /// the outputs of an earlier version of the file.
    ///
    /// A recording that the user named is processed whatever its app and length, also when an earlier look
    /// skipped it.
    fn scan(&mut self) -> Result<()> {
        let mut changed = false;
        for name in self.system.recordings()? {
            if self.only_name().is_some_and(|only| only != name) {
                continue;
            }
            let named = self.only.is_some();
            let Some(start) = decide::recording_start(&name) else {
                continue;
            };
            let known = self.entries.get(&name).cloned();
            if known.as_ref().is_some_and(Self::has_pending_copy) {
                self.present.insert(name.clone());
                continue;
            }
            if known.as_ref().is_some_and(Self::has_pending_files) {
                continue;
            }
            if known.as_ref().is_some_and(|entry| entry.published_delivery().is_some()) {
                continue;
            }
            let in_flight = known
                .as_ref()
                .is_some_and(|entry| entry.delivery.is_some() || entry.status == Status::Destination);
            if !in_flight {
                match self.adjacent_state(&name) {
                    None => continue,
                    Some(true) => {
                        let (size, mtime) = match self.system.stat(&name) {
                            Ok(stat) => stat,
                            Err(error) => {
                                log::warn(format!("{name}: could not read the recording: {error}"));
                                continue;
                            }
                        };
                        let same = known
                            .as_ref()
                            .filter(|entry| entry.size == size && entry.mtime == mtime);
                        if same.is_some_and(|entry| entry.completed.is_some()) {
                            continue;
                        }
                        let entry = if let Some(existing) = same.cloned() {
                            if let Some(completion) = self.legacy_completion(&name, &existing) {
                                self.upgrade_legacy(&name, &existing, completion)
                            } else {
                                let mut adopted = state::succeeded(&existing, Status::Minutes);
                                adopted.completed = Some(self.adjacent_completion(&name));
                                adopted.placed = None;
                                adopted.delivery = None;
                                adopted
                            }
                        } else {
                            let mut entry = Entry::new(Status::Minutes, size, mtime, Value::Object(Default::default()));
                            entry.completed = Some(self.adjacent_completion(&name));
                            entry
                        };
                        self.entries.insert(name.clone(), entry);
                        self.save()?;
                        continue;
                    }
                    Some(false) => {}
                }
            }
            if !named && start < self.rules.since && known.as_ref().is_none_or(|entry| entry.status == Status::Skipped)
            {
                continue;
            }
            let (size, mtime) = match self.system.stat(&name) {
                Ok(stat) => stat,
                Err(error) => {
                    log::warn(format!("{name}: could not read the recording: {error}"));
                    continue;
                }
            };
            let same = known
                .as_ref()
                .filter(|entry| {
                    entry.size == size && entry.mtime == mtime && !(named && entry.status == Status::Skipped)
                })
                .cloned();
            let same_files = same.as_ref().and_then(|entry| entry.files.clone());
            let mut refresh_completed = false;
            if let Some(existing) = same {
                let mut current = existing;
                if current.completed.is_none()
                    && let Some(completion) = self.legacy_completion(&name, &current)
                {
                    current = self.upgrade_legacy(&name, &current, completion);
                    self.entries.insert(name.clone(), current.clone());
                    changed = true;
                }
                if current.completed.is_some() {
                    if current.status == Status::Held {
                        if changed {
                            self.save()?;
                            changed = false;
                        }
                        continue;
                    }
                    if self.default_recreation_candidate(&name, &current) && !self.recreation_ready(&name, &current) {
                        if !named && start < self.rules.since && !Self::usable_probe(&current.probe) {
                            if changed {
                                self.save()?;
                                changed = false;
                            }
                            continue;
                        }
                        refresh_completed = true;
                        if changed {
                            self.save()?;
                            changed = false;
                        }
                    } else {
                        if self.recreation_ready(&name, &current) {
                            self.present.insert(name.clone());
                        }
                        if changed {
                            self.save()?;
                            changed = false;
                        }
                        continue;
                    }
                } else {
                    if changed {
                        self.save()?;
                        changed = false;
                    }
                    if named
                        && self.may_start_generation(&name, &current)
                        && current.status == Status::Minutes
                        && !self.system.cached_stage1(&name)
                    {
                        if let Err(error) = self.system.discard_job(&name) {
                            log::warn(format!(
                                "{name}: could not empty its job folder, left for the next look: {error}"
                            ));
                            continue;
                        }
                        let transcribed = Entry {
                            status: Status::Transcribe,
                            ..current
                        };
                        self.entries.insert(name.clone(), transcribed);
                        changed = true;
                        log::info(format!("{name}: stage 1 inputs are missing, waits for transcription"));
                    }
                    self.present.insert(name.clone());
                    continue;
                }
            }
            if !named && start < self.rules.since && !refresh_completed {
                continue;
            }
            let data = match self.system.probe(&name) {
                Ok(data) => data,
                Err(error) => {
                    // An unreadable file is left for the next look.
                    log::warn(format!("{name}: could not probe: {error}"));
                    continue;
                }
            };
            let probe = probe_of(&data);
            let usual = decide::disqualification(&probe, &self.rules.apps, self.rules.min_seconds);
            let reason = if named {
                decide::disqualification_when_named(&probe)
            } else {
                usual.clone()
            };
            if let Some(delivery) = self.entries.get(&name).and_then(|entry| entry.delivery.as_ref())
                && let (Some(route), Some(placement)) = (&delivery.route, &delivery.placement)
                && let Err(error) = self.system.clean_placement(&delivery.artifact, route, placement, true)
            {
                log::warn(format!(
                    "{name}: could not remove the superseded placement files: {error}"
                ));
            }
            if reason.is_none()
                && let Err(error) = self.system.discard_job(&name)
            {
                log::warn(format!(
                    "{name}: could not empty its job folder, left for the next look: {error}"
                ));
                continue;
            }
            log::info(match (&reason, &usual) {
                (Some(reason), _) => format!("{name}: skipped, {reason}"),
                (None, Some(usual)) => format!("{name}: waits for transcription, named although {usual}"),
                (None, None) => format!("{name}: waits for transcription"),
            });
            let status = if reason.is_some() {
                Status::Skipped
            } else {
                Status::Transcribe
            };
            let entry = Entry {
                reason: reason.unwrap_or_default(),
                files: same_files,
                ..Entry::new(status, size, mtime, data)
            };
            self.present.insert(name.clone());
            self.entries.insert(name, entry);
            changed = true;
        }
        if changed {
            self.save()?;
        }
        Ok(())
    }

    fn accept_redo(&mut self, name: &str) -> Result<()> {
        if !self.rules.generate {
            return Err(Error::new("--redo needs generation enabled"));
        }
        let entry = self
            .entries
            .get(name)
            .cloned()
            .ok_or_else(|| Error::new(format!("{name}: no finished minutes recorded for this recording")))?;
        if entry.delivery.is_some() || entry.status == Status::Destination {
            return Err(Error::new(format!(
                "{name}: a delivery is pending; finish placement with run-one or run first"
            )));
        }
        let completion = entry
            .completed
            .clone()
            .ok_or_else(|| Error::new(format!("{name}: no finished minutes recorded for this recording")))?;
        let (size, mtime) = self.system.stat(name)?;
        if (size, mtime) != (entry.size, entry.mtime) {
            return Err(Error::new(format!(
                "{name}: the recording changed since its minutes were made"
            )));
        }
        match report_status(self.system, &completion) {
            ReportStatus::Placed => {
                return Err(Error::new(format!(
                    "{name}: the old report is still at {} ({}); move or delete it first",
                    completion.destination, completion.path
                )));
            }
            ReportStatus::Unavailable => {
                return Err(Error::new(format!(
                    "{name}: the old report location is unavailable or unreadable"
                )));
            }
            ReportStatus::Missing => {}
        }
        if self.system.bundled_default_output() {
            let root = self.system.recordings_root().to_string();
            let path = RelativePath::new(decide::report_name(name))?;
            match self.system.completion_status(&root, &path) {
                ReportStatus::Missing => {}
                ReportStatus::Placed => {
                    return Err(Error::new(format!(
                        "{name}: the new report target {path} already exists; move it first"
                    )));
                }
                ReportStatus::Unavailable => {
                    return Err(Error::new(format!("{name}: the new report target is not usable")));
                }
            }
        }
        let _ = self.system.preflight_destination(name, &entry)?;
        let cached = Self::usable_probe(&entry.probe) && self.system.cached_stage1(name);
        if !cached {
            self.system.discard_job(name)?;
        }
        let mut next = entry;
        next.completed = None;
        next.placed = None;
        next.delivery = None;
        next.running = None;
        next.attempts = 0;
        next.reason = String::new();
        next.manual_minutes = Some(true);
        next.status = if cached { Status::Minutes } else { Status::Transcribe };
        self.entries.insert(name.into(), next);
        self.save()?;
        log::info(format!("{name}: redo accepted"));
        Ok(())
    }

    fn waiting(&self) -> Vec<Waiting> {
        self.entries
            .iter()
            .filter_map(|(name, entry)| {
                if self.failed_now.contains(name) {
                    return None;
                }
                if Self::has_pending_copy(entry) {
                    if !self.present.contains(name) {
                        return None;
                    }
                    let start = decide::recording_start(name)?;
                    return Some(Waiting {
                        name: name.clone(),
                        start,
                        stage: Stage::Destination,
                    });
                }
                if Self::has_pending_files(entry) {
                    if self.recording() {
                        return None;
                    }
                    let start = decide::recording_start(name)?;
                    return Some(Waiting {
                        name: name.clone(),
                        start,
                        stage: Stage::Destination,
                    });
                }
                if !self.present.contains(name) {
                    return None;
                }
                if entry.completed.is_some() && !matches!(entry.status, Status::Minutes | Status::Destination) {
                    return None;
                }
                if entry.named_only()
                    && entry.completed.is_none()
                    && entry.status != Status::Destination
                    && !self.named(name)
                {
                    return None;
                }
                let stage = match entry.status {
                    Status::Transcribe => Stage::Transcribe,
                    Status::Minutes if self.may_start_generation(name, entry) => {
                        if entry.completed.is_some() {
                            if !self.recreation_ready(name, entry) {
                                return None;
                            }
                        } else if self.has_adjacent_report(name, entry) {
                            return None;
                        }
                        Stage::Minutes
                    }
                    Status::Minutes => return None,
                    Status::Destination => Stage::Destination,
                    Status::Done | Status::Held | Status::Skipped => return None,
                };
                let start = decide::recording_start(name)?;
                if entry.completed.is_none() && self.has_adjacent_report(name, entry) {
                    return None;
                }
                Some(Waiting {
                    name: name.clone(),
                    start,
                    stage,
                })
            })
            .collect()
    }

    fn run_step(&mut self, stage: Stage, name: &str) -> Result<()> {
        if stage == Stage::Destination && Self::resuming_files_alone(&self.entries[name]) {
            return self.deliver(name, self.entries[name].clone());
        }
        let number = stage.number();
        let entry = state::started(&self.entries[name], stage);
        self.entries.insert(name.into(), entry.clone());
        self.save()?;
        log::info(format!("{name}: stage {number} starts"));
        let system = self.system;
        let threshold = self.rules.recording_threshold_sec;
        match stage {
            Stage::Transcribe => {
                if let Some(detail) = self.outcome(
                    name,
                    stage,
                    system.run_stage1(name, &entry, &|| is_recording(system, threshold)),
                ) {
                    let mut next = state::succeeded(&entry, Status::Minutes);
                    next.manual_minutes = Some(match entry.manual_minutes {
                        Some(true) => true,
                        _ => !self.rules.generate,
                    });
                    self.entries.insert(name.into(), next);
                    log::info(format!("{name}: transcription done {detail}"));
                    if !self.rules.generate {
                        if let Err(error) = system.clean_up(name) {
                            log::warn(format!(
                                "{name}: could not remove working files after transcription: {error}"
                            ));
                        }
                        system.notify("Transcript ready", &format!("{name} → {detail}"));
                    }
                }
            }
            Stage::Minutes => {
                let preflight = match system.preflight_destination(name, &entry) {
                    Ok(outcome) => outcome,
                    Err(error) => Outcome::Failed {
                        reason: format!("could not check the destination: {error}"),
                        will_repeat: false,
                    },
                };
                if !matches!(preflight, Outcome::Done(())) {
                    let _ = self.outcome::<()>(name, stage, Ok(preflight));
                    return self.save();
                }
                if let Some(artifact) = self.outcome(name, stage, system.run_stage2(name, &entry)) {
                    let mut next = state::succeeded(&entry, Status::Destination);
                    next.delivery = Some(Delivery {
                        artifact,
                        route: entry.placed.clone(),
                        placement: None,
                    });
                    self.entries.insert(name.into(), next);
                    log::info(format!("{name}: generation done"));
                }
            }
            Stage::Destination => return self.deliver(name, entry),
            Stage::Files => return self.deliver(name, entry),
        }
        self.save()
    }

    fn outcome<T>(&mut self, name: &str, stage: Stage, result: Result<Outcome<T>>) -> Option<T> {
        let outcome = result.unwrap_or_else(|error| Outcome::Failed {
            reason: format!("stage {} raised: {error}", stage.number()),
            will_repeat: false,
        });
        match outcome {
            Outcome::Done(result) => Some(result),
            Outcome::Stopped => {
                self.entries
                    .insert(name.into(), state::stopped_for_recording(&self.entries[name]));
                log::info(format!("{name}: stage {} stopped, a recording started", stage.number()));
                None
            }
            Outcome::Waiting(reason) => {
                let mut waiting = self.entries[name].clone();
                waiting.running = None;
                self.entries.insert(name.into(), waiting);
                log::warn(format!("{name}: waiting for destination: {reason}"));
                self.failed_now.insert(name.into());
                None
            }
            Outcome::Failed { reason, will_repeat } => {
                let max_attempts = if will_repeat { 1 } else { self.rules.max_attempts };
                let failed = state::failed(&self.entries[name], &reason, max_attempts);
                log::warn(format!(
                    "{name}: stage {} failed (attempt {}): {reason}",
                    stage.number(),
                    failed.attempts
                ));
                self.entries.insert(name.into(), failed);
                self.failed_now.insert(name.into());
                self.announce_if_held(name);
                None
            }
        }
    }

    fn wait_destination(&mut self, name: &str, reason: String) -> Result<()> {
        let mut waiting = self.entries[name].clone();
        waiting.running = None;
        self.entries.insert(name.into(), waiting);
        log::warn(format!("{name}: waiting for destination: {reason}"));
        self.failed_now.insert(name.into());
        self.save()
    }

    fn deliver(&mut self, name: &str, mut entry: Entry) -> Result<()> {
        let system = self.system;
        let Some(mut delivery) = entry.delivery.take() else {
            if Self::has_pending_files(&entry) {
                return self.finish_files_gave_up(
                    name,
                    "the delivery record is missing while files work is pending".into(),
                );
            }
            self.outcome::<()>(name, Stage::Destination, Err(Error::new("no verified artifact")));
            return self.save();
        };
        let route = match delivery.route.take() {
            Some(route) => route,
            None => {
                let result = system.choose_destination(name, &entry, &delivery.artifact);
                let Some(route) = self.outcome(name, Stage::Destination, result) else {
                    return self.save();
                };
                delivery.route = Some(route.clone());
                entry.delivery = Some(delivery.clone());
                self.entries.insert(name.into(), entry.clone());
                self.save()?;
                route
            }
        };
        delivery.route = Some(route.clone());
        if delivery.placement.is_none() {
            let resolved = match system.resolve_destination(&route.destination) {
                Ok(outcome) => outcome,
                Err(error) => Outcome::Failed {
                    reason: format!("could not resolve the destination: {error}"),
                    will_repeat: false,
                },
            };
            match resolved {
                Outcome::Done(root) => {
                    let placement = match Self::plan_placement(system, name, &route, root) {
                        Ok(placement) => placement,
                        Err(error) => {
                            entry.delivery = Some(delivery.clone());
                            self.entries.insert(name.into(), entry.clone());
                            let _ = self.outcome::<String>(
                                name,
                                Stage::Destination,
                                Ok(Outcome::Failed {
                                    reason: format!("could not plan the placement: {error}"),
                                    will_repeat: false,
                                }),
                            );
                            return self.save();
                        }
                    };
                    delivery.placement = Some(placement);
                    entry.delivery = Some(delivery.clone());
                    self.entries.insert(name.into(), entry.clone());
                    self.save()?;
                }
                Outcome::Waiting(reason) => {
                    entry.delivery = Some(delivery.clone());
                    self.entries.insert(name.into(), entry.clone());
                    return self.wait_destination(name, reason);
                }
                outcome => {
                    entry.delivery = Some(delivery.clone());
                    self.entries.insert(name.into(), entry.clone());
                    let _ = self.outcome::<String>(name, Stage::Destination, Ok(outcome));
                    return self.save();
                }
            }
        }
        let placement = delivery.placement.as_ref().expect("pinned before writing").clone();
        let already_published = matches!(entry.status, Status::Minutes | Status::Done) && entry.completed.is_some();
        let resume_copy = entry.completed.is_some() && placement.copy.as_ref().is_some_and(|copy| !copy.placed);
        if !already_published && !resume_copy {
            let result = match system.place_artifact(name, &entry, &delivery.artifact, &route, &placement) {
                Ok(outcome) => outcome,
                Err(error) => Outcome::Failed {
                    reason: format!("could not place the report: {error}"),
                    will_repeat: false,
                },
            };
            let Some(path) = self.outcome(name, Stage::Destination, Ok(result)) else {
                return self.save();
            };
            let status = if route.adjacent_html(name) {
                Status::Minutes
            } else {
                Status::Done
            };
            let mut next = state::succeeded(&entry, status);
            next.delivery = Some(delivery.clone());
            next.placed = (status == Status::Done).then(|| route.clone());
            next.completed = Some(Completion {
                destination: route.destination.clone(),
                root: Some(placement.root.clone()),
                path: route.path.clone(),
                at: Some(system.local_time()),
            });
            if next.files.is_none() && system.files_configured() {
                next.files = Some(FilesWork {
                    recordings_root: system.recordings_root().to_string(),
                    attempts: 0,
                    uploaded_urls: Vec::new(),
                    phase: FilesPhase::Script,
                });
            }
            self.entries.insert(name.into(), next);
            self.save()?;
            let file = path.rsplit('/').next().unwrap_or(&path);
            system.notify("Minutes ready", &format!("{name} → {file}"));
        }
        let current = self.entries[name].clone();
        let Some(current_delivery) = current.delivery.clone() else {
            return Ok(());
        };
        let pending_copy = current_delivery
            .placement
            .as_ref()
            .and_then(|placement| placement.copy.as_ref())
            .filter(|copy| !copy.placed)
            .cloned();
        if let Some(copy) = pending_copy {
            let placement = current_delivery
                .placement
                .as_ref()
                .expect("a planned copy has a placement");
            let result = match system.place_copy(name, &current, &current_delivery.artifact, &copy, placement) {
                Ok(outcome) => outcome,
                Err(error) => Outcome::Failed {
                    reason: format!("could not place the recording copy: {error}"),
                    will_repeat: false,
                },
            };
            match result {
                Outcome::Done(_) => {
                    let mut next = state::succeeded(&current, current.status);
                    if let Some(copy_state) = next
                        .delivery
                        .as_mut()
                        .and_then(|delivery| delivery.placement.as_mut())
                        .and_then(|placement| placement.copy.as_mut())
                    {
                        copy_state.placed = true;
                    }
                    self.entries.insert(name.into(), next);
                    self.save()?;
                }
                Outcome::Stopped => {
                    self.entries
                        .insert(name.into(), state::stopped_for_recording(&self.entries[name]));
                    return self.save();
                }
                Outcome::Waiting(reason) => {
                    let mut waiting = self.entries[name].clone();
                    waiting.running = None;
                    self.entries.insert(name.into(), waiting);
                    log::warn(format!("{name}: waiting for destination: {reason}"));
                    self.failed_now.insert(name.into());
                    return self.save();
                }
                Outcome::Failed { reason, .. } => {
                    {
                        let failed = self.entries.get_mut(name).expect("entry exists");
                        failed.running = None;
                        failed.attempts += 1;
                        failed.reason = reason;
                    }
                    let attempts = self.entries[name].attempts;
                    let reason = self.entries[name].reason.clone();
                    log::warn(format!("{name}: stage 3 failed (attempt {attempts}): {reason}"));
                    self.failed_now.insert(name.into());
                    return self.save();
                }
            }
        }
        let current = self.entries[name].clone();
        if current.delivery.is_none() {
            return Ok(());
        }
        if Self::has_pending_files(&current) {
            self.run_files_step(name)?;
        }
        let current = self.entries[name].clone();
        let Some(current_delivery) = current.delivery.clone() else {
            return Ok(());
        };
        if Self::has_pending_files(&current) {
            return Ok(());
        }
        if Self::finish_placement(system, name, &current_delivery) {
            self.entries.get_mut(name).expect("just saved publication").delivery = None;
            self.save()?;
        }
        Ok(())
    }

    fn finish_files_gave_up(&mut self, name: &str, reason: String) -> Result<()> {
        let system = self.system;
        let mut next = self.entries[name].clone();
        if let Some(work) = next.files.as_mut() {
            work.phase = FilesPhase::Finished {
                error: Some(reason.clone()),
            };
        }
        next.running = None;
        self.entries.insert(name.into(), next);
        self.save()?;
        log::error(format!("{name}: Files stage gave up: {reason}"));
        system.notify("Files stage gave up", &format!("{name}: {reason}"));
        Ok(())
    }

    fn files_retry_or_finish(&mut self, name: &str, reason: String, non_retryable: bool) -> Result<()> {
        let attempts = self.entries[name].files.as_ref().map_or(0, |work| work.attempts);
        if non_retryable || attempts >= self.rules.max_attempts {
            return self.finish_files_gave_up(name, reason);
        }
        log::warn(format!("{name}: files stage failed (attempt {attempts}): {reason}"));
        let mut next = self.entries[name].clone();
        next.running = None;
        self.entries.insert(name.into(), next);
        self.failed_now.insert(name.into());
        self.save()?;
        Ok(())
    }

    fn run_files_step(&mut self, name: &str) -> Result<()> {
        let system = self.system;
        let current = self.entries[name].clone();
        let Some(delivery) = current.delivery.clone() else {
            return Ok(());
        };
        let Some(work) = current.files.clone() else {
            return Ok(());
        };
        if matches!(work.phase, FilesPhase::Finished { .. }) {
            return Ok(());
        }
        if matches!(work.phase, FilesPhase::Script) && !system.files_configured() {
            return self.finish_files_gave_up(name, "the files stage is no longer configured".into());
        }
        if work.attempts >= self.rules.max_attempts {
            return self.finish_files_gave_up(
                name,
                format!("files stage reached its attempt limit of {}", self.rules.max_attempts),
            );
        }
        // Like transcription, the files stage copies the recording and may upload: it waits for the recording to end.
        if self.recording() {
            log::info(format!("{name}: files stage waits while a recording is being made"));
            return Ok(());
        }
        {
            let next = self.entries.get_mut(name).expect("a waiting entry exists");
            if let Some(work) = next.files.as_mut() {
                work.attempts += 1;
            }
            next.running = None;
        }
        self.save()?;
        let current = self.entries[name].clone();
        log::info(format!("{name}: stage {} starts", Stage::Files.number()));
        match current.files.as_ref().expect("files work").phase.clone() {
            FilesPhase::Script => {
                let threshold = self.rules.recording_threshold_sec;
                let result = match system.run_files(name, &current, &delivery, &|| is_recording(system, threshold)) {
                    Ok(outcome) => outcome,
                    Err(error) => {
                        self.files_retry_or_finish(name, format!("files stage raised: {error}"), false)?;
                        return Ok(());
                    }
                };
                let accepted = match result {
                    Outcome::Done(accepted) => accepted,
                    Outcome::Stopped => {
                        // Stopped because a recording started: not the script's fault, so the attempt is given back.
                        let mut stopped = self.entries[name].clone();
                        if let Some(work) = stopped.files.as_mut() {
                            work.attempts = work.attempts.saturating_sub(1);
                        }
                        stopped.running = None;
                        self.entries.insert(name.into(), stopped);
                        log::info(format!(
                            "{name}: stage {} stopped, a recording started",
                            Stage::Files.number()
                        ));
                        self.failed_now.insert(name.into());
                        return self.save();
                    }
                    Outcome::Waiting(reason) => {
                        self.files_retry_or_finish(name, reason, false)?;
                        return Ok(());
                    }
                    Outcome::Failed { reason, will_repeat } => {
                        self.files_retry_or_finish(name, reason, will_repeat)?;
                        return Ok(());
                    }
                };
                let mut next = self.entries[name].clone();
                if let Some(work) = next.files.as_mut() {
                    for url in &accepted.uploaded_urls {
                        log::info(format!("{name}: uploaded {url}"));
                        work.uploaded_urls.push(url.clone());
                    }
                    work.phase = FilesPhase::Apply {
                        plan: accepted.plan,
                        next: 0,
                    };
                }
                self.entries.insert(name.into(), next);
                self.save()?;
            }
            FilesPhase::Apply { .. } => {}
            FilesPhase::Finished { .. } => return Ok(()),
        }
        loop {
            let current = self.entries[name].clone();
            let Some(work) = current.files.clone() else {
                return Ok(());
            };
            let FilesPhase::Apply { plan, next } = work.phase else {
                return Ok(());
            };
            if next >= plan.actions.len() {
                let mut done = current.clone();
                if let Some(work) = done.files.as_mut() {
                    work.phase = FilesPhase::Finished { error: None };
                }
                done.running = None;
                self.entries.insert(name.into(), done);
                self.save()?;
                return Ok(());
            }
            let action = plan.actions[next].clone();
            match action {
                PlannedFilesAction::Place(place) => {
                    if let Err(error) = system.clean_files_receipt(&delivery.artifact, &place, next, false) {
                        log::warn(format!(
                            "{name}: could not remove temporary files placement copy: {error}"
                        ));
                    }
                    let result = match system.place_files_input(name, &current, &delivery.artifact, &plan, next, &place)
                    {
                        Ok(outcome) => outcome,
                        Err(error) => Outcome::Failed {
                            reason: format!("could not place files input: {error}"),
                            will_repeat: false,
                        },
                    };
                    match result {
                        Outcome::Done(()) => {
                            let mut advanced = current.clone();
                            if let Some(work) = advanced.files.as_mut() {
                                work.phase = FilesPhase::Apply {
                                    plan: plan.clone(),
                                    next: next + 1,
                                };
                            }
                            self.entries.insert(name.into(), advanced);
                            self.save()?;
                            if let Err(error) = system.clean_files_receipt(&delivery.artifact, &place, next, true) {
                                log::warn(format!("{name}: could not remove files placement receipt: {error}"));
                            }
                        }
                        Outcome::Stopped => return Ok(()),
                        Outcome::Waiting(reason) => {
                            let mut waiting = self.entries[name].clone();
                            if let Some(work) = waiting.files.as_mut() {
                                work.attempts = work.attempts.saturating_sub(1);
                            }
                            waiting.running = None;
                            self.entries.insert(name.into(), waiting);
                            log::warn(format!("{name}: waiting for destination: {reason}"));
                            self.failed_now.insert(name.into());
                            self.save()?;
                            return Ok(());
                        }
                        Outcome::Failed { reason, will_repeat } => {
                            self.files_retry_or_finish(name, reason, will_repeat)?;
                            return Ok(());
                        }
                    }
                }
                PlannedFilesAction::Delete { sha256 } => {
                    match system.trash_recording(name, &current, &plan, &sha256) {
                        TrashResult::Trashed => {
                            log::info(format!("{name}: recording moved to the trash"));
                            system.notify("Recording moved to the trash", name);
                        }
                        TrashResult::Refused(reason) => {
                            log::warn(format!("{name}: recording delete refused: {reason}"));
                        }
                    }
                    let mut advanced = current.clone();
                    if let Some(work) = advanced.files.as_mut() {
                        work.phase = FilesPhase::Apply {
                            plan: plan.clone(),
                            next: next + 1,
                        };
                    }
                    self.entries.insert(name.into(), advanced);
                    self.save()?;
                }
            }
        }
    }

    fn finish_placement(system: &S, name: &str, delivery: &Delivery) -> bool {
        let Some(route) = delivery.route.as_ref() else {
            log::warn(format!("{name}: cannot clean up after placement without a route"));
            return false;
        };
        let Some(placement) = delivery.placement.as_ref() else {
            log::warn(format!(
                "{name}: cannot clean up after placement without a pinned destination root"
            ));
            return false;
        };
        let result = system
            .clean_job_residue(name, None)
            .and_then(|()| system.clean_placement(&delivery.artifact, route, placement, true));
        if let Err(error) = result {
            log::warn(format!("{name}: could not clean up after placement: {error}"));
            return false;
        }
        if let Err(error) = system.clean_up(name) {
            log::warn(format!(
                "{name}: could not remove working files after placement: {error}"
            ));
        }
        true
    }

    fn announce_if_held(&self, name: &str) {
        let entry = &self.entries[name];
        if entry.status == Status::Held {
            log::error(format!(
                "{name}: held after {} attempts: {}",
                entry.attempts, entry.reason
            ));
            let message = format!("{name}: gave up after {} attempts. {}", entry.attempts, entry.reason);
            self.system.notify("Minutes not made", &message);
        }
    }
}

#[cfg(test)]
mod tests {
    use std::cell::{Cell, RefCell};
    use std::collections::{BTreeMap, HashMap, VecDeque};

    use std::collections::BTreeSet;

    use serde_json::json;

    use super::*;
    use crate::error::Error;
    use crate::protocol::{Artifact, FilesSource, RECORDINGS, RelativePath, ReportMetadata};

    const A: &str = "2026-11-26_10-00-00_GoogleMeet.mp4";
    const B: &str = "2026-11-26_11-00-00_ZoomWeb.mp4";
    const C: &str = "2026-11-26_12-00-00_GoogleMeet.mp4";
    const OLD: &str = "2026-11-20_09-00-00_GoogleMeet.mp4";
    const MANUAL: &str = "2026-11-26_09-00-00_Manual.mp4";

    fn rules() -> Rules {
        rules_with_generate(true)
    }

    fn rules_with_generate(generate: bool) -> Rules {
        Rules {
            apps: vec!["GoogleMeet".into(), "ZoomWeb".into()],
            min_seconds: 300.0,
            since: LocalTime::new(2026, 11, 25, 0, 0, 0).unwrap(),
            max_attempts: 3,
            recording_threshold_sec: 60.0,
            generate,
        }
    }

    fn probe(app: &str, tracks: usize, seconds: f64) -> Value {
        json!({"meeting_assistant": {"app": app}, "audio_tracks": vec![json!({}); tracks], "duration_sec": seconds})
    }

    fn meeting(app: &str) -> Value {
        probe(app, 2, 1800.0)
    }

    enum Script {
        Outcome(Outcome),
        StopIfRecording,
    }

    enum FilesScript {
        Done(AcceptedFiles),
        Failed {
            reason: String,
            will_repeat: bool,
        },
        Error(String),
        /// Stops as the host does when a recording starts during the script.
        Stopped,
    }

    type SavePredicate = Box<dyn Fn(&Entries) -> bool>;

    /// Records what the runner asks for; stage outcomes are scripted per recording.
    struct Fake {
        files: BTreeMap<String, Value>,
        stats: RefCell<BTreeMap<String, (u64, f64)>>,
        /// Adjacent default reports, by recording name, as in earlier tests.
        reports: RefCell<Vec<String>>,
        /// Other reports at their physical root and relative path.
        extra_reports: RefCell<BTreeSet<(String, String)>>,
        recordings_root: String,
        destinations: RefCell<BTreeMap<String, String>>,
        available_roots: RefCell<BTreeSet<String>>,
        routes: RefCell<BTreeMap<String, Route>>,
        cached: RefCell<BTreeSet<String>>,
        bundled: Cell<bool>,
        adjacent_unavailable: RefCell<BTreeSet<String>>,
        state: RefCell<Entries>,
        calls: RefCell<Vec<(u8, String)>>,
        outcomes: RefCell<HashMap<(u8, String), VecDeque<Script>>>,
        /// A recording is being made from this many calls on.
        recording_from_call: Cell<Option<usize>>,
        recording_now: Cell<bool>,
        place_fails: Cell<bool>,
        cleanup_fails: Cell<bool>,
        make_parents: Cell<bool>,
        copy_recording: Cell<bool>,
        copy_fails: Cell<bool>,
        copies: RefCell<BTreeSet<(String, String)>>,
        destinations_chosen: Cell<u32>,
        discarded: RefCell<Vec<String>>,
        dirty: RefCell<BTreeSet<String>>,
        discard_fails: Cell<bool>,
        cleaned: RefCell<Vec<String>>,
        notices: RefCell<Vec<String>>,
        probed: RefCell<Vec<String>>,
        awake: Cell<u32>,
        files_configured: Cell<bool>,
        files_allow_delete: Cell<bool>,
        files_outcomes: RefCell<HashMap<String, VecDeque<FilesScript>>>,
        files_calls: RefCell<Vec<String>>,
        digests: RefCell<BTreeMap<String, String>>,
        placed_files: RefCell<BTreeMap<(String, String), String>>,
        files_receipts: RefCell<BTreeSet<(String, String)>>,
        files_place_fails: Cell<bool>,
        save_fails_when: RefCell<Option<SavePredicate>>,
        trash_available: Cell<bool>,
        trashed: RefCell<Vec<String>>,
        trash_attempts: RefCell<Vec<String>>,
    }

    impl Default for Fake {
        fn default() -> Fake {
            let mut destinations = BTreeMap::new();
            destinations.insert(RECORDINGS.into(), "/r".into());
            let mut available_roots = BTreeSet::new();
            available_roots.insert("/r".into());
            Fake {
                files: BTreeMap::new(),
                stats: RefCell::new(BTreeMap::new()),
                reports: RefCell::new(Vec::new()),
                extra_reports: RefCell::new(BTreeSet::new()),
                recordings_root: "/r".into(),
                destinations: RefCell::new(destinations),
                available_roots: RefCell::new(available_roots),
                routes: RefCell::new(BTreeMap::new()),
                cached: RefCell::new(BTreeSet::new()),
                bundled: Cell::new(true),
                adjacent_unavailable: RefCell::new(BTreeSet::new()),
                state: RefCell::new(Entries::new()),
                calls: RefCell::new(Vec::new()),
                outcomes: RefCell::new(HashMap::new()),
                recording_from_call: Cell::new(None),
                recording_now: Cell::new(false),
                place_fails: Cell::new(false),
                cleanup_fails: Cell::new(false),
                make_parents: Cell::new(false),
                copy_recording: Cell::new(false),
                copy_fails: Cell::new(false),
                copies: RefCell::new(BTreeSet::new()),
                destinations_chosen: Cell::new(0),
                discarded: RefCell::new(Vec::new()),
                dirty: RefCell::new(BTreeSet::new()),
                discard_fails: Cell::new(false),
                cleaned: RefCell::new(Vec::new()),
                notices: RefCell::new(Vec::new()),
                probed: RefCell::new(Vec::new()),
                awake: Cell::new(0),
                files_configured: Cell::new(false),
                files_allow_delete: Cell::new(false),
                files_outcomes: RefCell::new(HashMap::new()),
                files_calls: RefCell::new(Vec::new()),
                digests: RefCell::new(BTreeMap::new()),
                placed_files: RefCell::new(BTreeMap::new()),
                files_receipts: RefCell::new(BTreeSet::new()),
                files_place_fails: Cell::new(false),
                save_fails_when: RefCell::new(None),
                trash_available: Cell::new(true),
                trashed: RefCell::new(Vec::new()),
                trash_attempts: RefCell::new(Vec::new()),
            }
        }
    }

    impl Fake {
        fn new(files: &[(&str, Value)]) -> Fake {
            Fake {
                files: files.iter().map(|(n, p)| (n.to_string(), p.clone())).collect(),
                ..Fake::default()
            }
        }

        fn add_destination(&self, id: &str, root: &str) {
            self.destinations.borrow_mut().insert(id.into(), root.into());
            self.available_roots.borrow_mut().insert(root.into());
        }

        fn route(&self, recording: &str, route: Route) {
            self.routes.borrow_mut().insert(recording.into(), route);
        }

        fn reports_at(&self, root: &str, path: &str) -> bool {
            if root == self.recordings_root
                && self
                    .reports
                    .borrow()
                    .iter()
                    .any(|recording| decide::report_name(recording) == path)
            {
                return true;
            }
            self.extra_reports
                .borrow()
                .contains(&(root.to_string(), path.to_string()))
        }

        fn add_report_at(&self, root: &str, path: &str) {
            self.extra_reports
                .borrow_mut()
                .insert((root.to_string(), path.to_string()));
        }

        fn remove_report_at(&self, root: &str, path: &str) {
            if root == self.recordings_root {
                self.reports
                    .borrow_mut()
                    .retain(|recording| decide::report_name(recording) != path);
            }
            self.extra_reports
                .borrow_mut()
                .remove(&(root.to_string(), path.to_string()));
        }

        fn script(&self, stage: u8, recording: &str, scripts: Vec<Script>) {
            self.outcomes
                .borrow_mut()
                .insert((stage, recording.into()), scripts.into());
        }

        fn enable_files(&self, allow_delete: bool) {
            self.files_configured.set(true);
            self.files_allow_delete.set(allow_delete);
        }

        fn files_script(&self, recording: &str, replies: Vec<FilesScript>) {
            self.files_outcomes
                .borrow_mut()
                .insert(recording.into(), replies.into());
        }

        fn digest_of(&self, recording: &str) -> String {
            self.digests
                .borrow()
                .get(recording)
                .cloned()
                .unwrap_or_else(|| crate::setup::sha256_hex(recording.as_bytes()))
        }

        fn set_digest(&self, recording: &str, digest: &str) {
            self.digests.borrow_mut().insert(recording.into(), digest.into());
        }

        fn fail_save_when(&self, predicate: impl Fn(&Entries) -> bool + 'static) {
            *self.save_fails_when.borrow_mut() = Some(Box::new(predicate));
        }

        fn stop_failing_save(&self) {
            *self.save_fails_when.borrow_mut() = None;
        }

        fn scripted(&self, stage: u8, recording: &str) -> Script {
            self.calls.borrow_mut().push((stage, recording.into()));
            let mut outcomes = self.outcomes.borrow_mut();
            let queue = outcomes.get_mut(&(stage, recording.to_string()));
            queue
                .and_then(VecDeque::pop_front)
                .unwrap_or(Script::Outcome(Outcome::Done(String::new())))
        }

        fn calls(&self) -> Vec<(u8, String)> {
            self.calls.borrow().clone()
        }

        fn files_calls(&self) -> Vec<String> {
            self.files_calls.borrow().clone()
        }

        fn entry(&self, name: &str) -> Entry {
            self.state.borrow()[name].clone()
        }

        fn run(&self) -> String {
            Runner::new(self, rules(), None).run().unwrap()
        }

        fn run_with_rules(&self, rules: Rules) -> String {
            Runner::new(self, rules, None).run().unwrap()
        }
    }

    fn calls(items: &[(u8, &str)]) -> Vec<(u8, String)> {
        items.iter().map(|(stage, name)| (*stage, name.to_string())).collect()
    }

    impl System for Fake {
        fn recordings(&self) -> Result<Vec<String>> {
            let trashed = self.trashed.borrow();
            Ok(self
                .files
                .keys()
                .filter(|name| !trashed.contains(*name))
                .cloned()
                .collect())
        }
        fn adjacent_report(&self, recording: &str) -> Result<bool> {
            if self.adjacent_unavailable.borrow().contains(recording) {
                return Err(Error::new("the adjacent report is not readable"));
            }
            Ok(self.reports_at(&self.recordings_root, &decide::report_name(recording)))
        }
        fn recordings_root(&self) -> &str {
            &self.recordings_root
        }
        fn bundled_default_output(&self) -> bool {
            self.bundled.get()
        }
        fn resolve_destination(&self, destination: &str) -> Result<Outcome<String>> {
            let Some(root) = self.destinations.borrow().get(destination).cloned() else {
                return Ok(Outcome::Waiting(format!("unapproved destination {destination:?}")));
            };
            if !self.available_roots.borrow().contains(&root) {
                return Ok(Outcome::Waiting(format!("destination root {root} is not available")));
            }
            Ok(Outcome::Done(root))
        }
        fn completion_status(&self, root: &str, path: &RelativePath) -> ReportStatus {
            if !self.available_roots.borrow().contains(root) {
                return ReportStatus::Unavailable;
            }
            if self.reports_at(root, path.as_str()) {
                ReportStatus::Placed
            } else {
                ReportStatus::Missing
            }
        }
        fn cached_stage1(&self, recording: &str) -> bool {
            self.cached.borrow().contains(recording)
        }
        fn placement_options(&self) -> PlacementOptions {
            PlacementOptions {
                make_parents: self.make_parents.get(),
                copy_recording: self.copy_recording.get(),
            }
        }
        fn preflight_destination(&self, _recording: &str, _entry: &Entry) -> Result<Outcome<()>> {
            if !self.bundled.get() {
                return Ok(Outcome::Done(()));
            }
            match self.resolve_destination(RECORDINGS)? {
                Outcome::Done(_) => Ok(Outcome::Done(())),
                Outcome::Waiting(reason) => Ok(Outcome::Waiting(reason)),
                Outcome::Failed { reason, will_repeat } => Ok(Outcome::Failed { reason, will_repeat }),
                Outcome::Stopped => Ok(Outcome::Stopped),
            }
        }
        fn stat(&self, recording: &str) -> Result<(u64, f64)> {
            Ok(self.stats.borrow().get(recording).copied().unwrap_or((1, 1.0)))
        }
        fn probe(&self, recording: &str) -> Result<Value> {
            self.probed.borrow_mut().push(recording.into());
            Ok(self.files[recording].clone())
        }
        fn in_progress_mtimes(&self) -> Result<Vec<f64>> {
            let from_call = self
                .recording_from_call
                .get()
                .is_some_and(|n| self.calls.borrow().len() >= n);
            Ok(if self.recording_now.get() || from_call {
                vec![100.0]
            } else {
                vec![]
            })
        }
        fn now(&self) -> f64 {
            110.0
        }
        fn local_time(&self) -> String {
            "2026-11-26T10:05:00".into()
        }
        fn run_stage1(&self, recording: &str, _entry: &Entry, should_stop: &dyn Fn() -> bool) -> Result<Outcome> {
            if self.dirty.borrow().contains(recording) {
                return Err(Error::new("stage 1 started on a job folder stage 2 wrote in"));
            }
            Ok(match self.scripted(1, recording) {
                Script::Outcome(outcome) => outcome,
                Script::StopIfRecording if should_stop() => Outcome::Stopped,
                Script::StopIfRecording => Outcome::Done(String::new()),
            })
        }
        fn run_stage2(&self, recording: &str, _entry: &Entry) -> Result<Outcome<VerifiedArtifact>> {
            match self.scripted(2, recording) {
                Script::Outcome(Outcome::Done(_)) => Ok(Outcome::Done(VerifiedArtifact {
                    storage: RelativePath::new("verified").unwrap(),
                    artifact: Artifact {
                        filename: RelativePath::new("report.html").unwrap(),
                        media_type: "text/html".into(),
                        size_bytes: 10,
                    },
                    metadata: ReportMetadata::default(),
                })),
                Script::Outcome(Outcome::Failed { reason, will_repeat }) => Ok(Outcome::Failed { reason, will_repeat }),
                Script::Outcome(Outcome::Stopped) => Ok(Outcome::Stopped),
                Script::Outcome(Outcome::Waiting(reason)) => Ok(Outcome::Waiting(reason)),
                Script::StopIfRecording => Err(Error::new("stage 2 has no stop")),
            }
        }
        fn choose_destination(
            &self,
            recording: &str,
            _entry: &Entry,
            _artifact: &VerifiedArtifact,
        ) -> Result<Outcome<Route>> {
            self.destinations_chosen.set(self.destinations_chosen.get() + 1);
            Ok(Outcome::Done(
                self.routes.borrow().get(recording).cloned().unwrap_or_else(|| Route {
                    destination: RECORDINGS.into(),
                    path: RelativePath::new(decide::report_name(recording)).unwrap(),
                }),
            ))
        }
        fn place_artifact(
            &self,
            recording: &str,
            _entry: &Entry,
            _artifact: &VerifiedArtifact,
            route: &Route,
            placement: &Placement,
        ) -> Result<Outcome<String>> {
            if !self.available_roots.borrow().contains(&placement.root) {
                return Ok(Outcome::Waiting(format!(
                    "destination root {} is not available",
                    placement.root
                )));
            }
            if self.place_fails.get() {
                return Err(Error::new("the report is a link"));
            }
            if !self.reports_at(&placement.root, route.path.as_str()) {
                if route.adjacent_html(recording) {
                    self.reports.borrow_mut().push(recording.into());
                } else {
                    self.add_report_at(&placement.root, route.path.as_str());
                }
            }
            Ok(Outcome::Done(format!("{}/{}", placement.root, route.path)))
        }
        fn place_copy(
            &self,
            _recording: &str,
            _entry: &Entry,
            _artifact: &VerifiedArtifact,
            copy: &RecordingCopy,
            placement: &Placement,
        ) -> Result<Outcome<String>> {
            if !self.available_roots.borrow().contains(&placement.root) {
                return Ok(Outcome::Waiting(format!(
                    "destination root {} is not available",
                    placement.root
                )));
            }
            if self.copy_fails.get() {
                return Err(Error::new(format!("{} already exists", copy.path)));
            }
            self.copies
                .borrow_mut()
                .insert((placement.root.clone(), copy.path.as_str().to_string()));
            Ok(Outcome::Done(format!("{}/{}", placement.root, copy.path)))
        }
        fn clean_placement(
            &self,
            _artifact: &VerifiedArtifact,
            _route: &Route,
            placement: &Placement,
            sealed: bool,
        ) -> Result<()> {
            if !self.available_roots.borrow().contains(&placement.root) {
                return Err(Error::new("destination root is not available"));
            }
            if sealed && self.cleanup_fails.get() {
                return Err(Error::new("receipt is busy"));
            }
            Ok(())
        }
        fn clean_job_residue(&self, _recording: &str, _keep: Option<&VerifiedArtifact>) -> Result<()> {
            Ok(())
        }
        fn discard_job(&self, recording: &str) -> Result<()> {
            if self.discard_fails.get() {
                return Err(Error::new("the job folder is busy"));
            }
            self.discarded.borrow_mut().push(recording.into());
            self.dirty.borrow_mut().remove(recording);
            Ok(())
        }
        fn files_configured(&self) -> bool {
            self.files_configured.get()
        }
        fn run_files(
            &self,
            recording: &str,
            _entry: &Entry,
            _delivery: &Delivery,
            _should_stop: &dyn Fn() -> bool,
        ) -> Result<Outcome<AcceptedFiles>> {
            self.files_calls.borrow_mut().push(recording.into());
            let reply = self
                .files_outcomes
                .borrow_mut()
                .get_mut(recording)
                .and_then(VecDeque::pop_front);
            match reply.unwrap_or_else(|| {
                FilesScript::Done(AcceptedFiles {
                    plan: FilesPlan {
                        sha256: self.digest_of(recording),
                        allow_delete_recording: false,
                        actions: Vec::new(),
                    },
                    uploaded_urls: Vec::new(),
                })
            }) {
                FilesScript::Done(accepted) => Ok(Outcome::Done(accepted)),
                FilesScript::Failed { reason, will_repeat } => Ok(Outcome::Failed { reason, will_repeat }),
                FilesScript::Error(reason) => Err(Error::new(reason)),
                FilesScript::Stopped => Ok(Outcome::Stopped),
            }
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
            let approved = self
                .destinations
                .borrow()
                .get(&action.destination)
                .cloned()
                .ok_or_else(|| Error::new(format!("unapproved destination {:?}", action.destination)))?;
            if approved != action.root {
                return Err(Error::new(format!(
                    "destination {:?} no longer maps to its pinned root",
                    action.destination
                )));
            }
            if !self.available_roots.borrow().contains(&action.root) {
                return Ok(Outcome::Waiting(format!(
                    "destination root {} is not available",
                    action.root
                )));
            }
            if self.files_place_fails.get() {
                return Err(Error::new("files place failed for the test"));
            }
            if action.source == FilesSource::RecordingCopy {
                if !self.files.contains_key(recording) {
                    return Err(Error::new("recording is not available"));
                }
                let (size, mtime) = self.stat(recording)?;
                if (size, mtime) != (entry.size, entry.mtime)
                    || !self.digest_of(recording).eq_ignore_ascii_case(&plan.sha256)
                {
                    return Err(Error::new("recording changed since the files script ran"));
                }
            }
            let receipt = format!("{}-files-{index}", artifact.storage.as_str());
            let key = (action.root.clone(), action.path.as_str().to_string());
            let existing = { self.placed_files.borrow().get(&key).cloned() };
            match existing {
                Some(owner) if owner == receipt => {}
                Some(_) => return Err(Error::new(format!("{} already exists", action.path))),
                None => {
                    self.placed_files.borrow_mut().insert(key, receipt.clone());
                }
            }
            self.files_receipts.borrow_mut().insert((action.root.clone(), receipt));
            Ok(Outcome::Done(()))
        }
        fn clean_files_receipt(
            &self,
            artifact: &VerifiedArtifact,
            action: &PlannedPlace,
            index: usize,
            sealed: bool,
        ) -> Result<()> {
            if sealed {
                let receipt = format!("{}-files-{index}", artifact.storage.as_str());
                self.files_receipts.borrow_mut().remove(&(action.root.clone(), receipt));
            }
            Ok(())
        }
        fn trash_recording(
            &self,
            recording: &str,
            entry: &Entry,
            plan: &FilesPlan,
            requested_sha256: &str,
        ) -> TrashResult {
            self.trash_attempts.borrow_mut().push(recording.into());
            if !self.files_configured.get() {
                return TrashResult::Refused("the files stage is not configured".into());
            }
            if !self.files_allow_delete.get() {
                return TrashResult::Refused("deleting the recording is not enabled".into());
            }
            if !plan.allow_delete_recording {
                return TrashResult::Refused("the files plan does not allow deleting the recording".into());
            }
            let Some(completion) = entry.completed.as_ref() else {
                return TrashResult::Refused("no completion record".into());
            };
            let Some(root) = completion.root.as_deref() else {
                return TrashResult::Refused("no recorded report root".into());
            };
            if self.completion_status(root, &completion.path) != ReportStatus::Placed {
                return TrashResult::Refused("the primary report is not at its recorded place".into());
            }
            if requested_sha256.len() != 64 || !requested_sha256.bytes().all(|byte| byte.is_ascii_hexdigit()) {
                return TrashResult::Refused("the delete sha256 must be 64 hexadecimal digits".into());
            }
            if !requested_sha256.eq_ignore_ascii_case(&plan.sha256) {
                return TrashResult::Refused("the delete sha256 does not match the staged recording".into());
            }
            let Some(work) = entry.files.as_ref() else {
                return TrashResult::Refused("no files state".into());
            };
            if work.recordings_root != self.recordings_root {
                return TrashResult::Refused("the recordings root changed".into());
            }
            if self.trashed.borrow().contains(&recording.to_string()) || !self.files.contains_key(recording) {
                return TrashResult::Refused("the recording is missing".into());
            }
            match self.stat(recording) {
                Ok(stat) if stat == (entry.size, entry.mtime) => {}
                Ok(_) => return TrashResult::Refused("the recording changed size or modification time".into()),
                Err(error) => return TrashResult::Refused(format!("reading the recording: {error}")),
            }
            if !self.digest_of(recording).eq_ignore_ascii_case(&plan.sha256) {
                return TrashResult::Refused("the recording changed its SHA-256".into());
            }
            if !self.trash_available.get() {
                return TrashResult::Refused("the trash is not available".into());
            }
            self.trashed.borrow_mut().push(recording.into());
            TrashResult::Trashed
        }
        fn clean_up(&self, recording: &str) -> Result<()> {
            self.cleaned.borrow_mut().push(recording.into());
            Ok(())
        }
        fn keep_awake(&self) {
            self.awake.set(self.awake.get() + 1);
        }
        fn notify(&self, title: &str, message: &str) {
            self.notices.borrow_mut().push(format!("{title}: {message}"));
        }
        fn load_state(&self) -> Result<Entries> {
            Ok(self.state.borrow().clone())
        }
        fn save_state(&self, entries: &Entries) -> Result<()> {
            let fail = {
                let predicate = self.save_fails_when.borrow();
                predicate.as_ref().is_some_and(|predicate| predicate(entries))
            };
            if fail {
                return Err(Error::new("state save was interrupted for the test"));
            }
            *self.state.borrow_mut() = entries.clone();
            Ok(())
        }
    }

    fn failure(reason: &str, will_repeat: bool) -> Script {
        Script::Outcome(Outcome::Failed {
            reason: reason.into(),
            will_repeat,
        })
    }

    fn artifact() -> VerifiedArtifact {
        VerifiedArtifact {
            storage: RelativePath::new("verified").unwrap(),
            artifact: Artifact {
                filename: RelativePath::new("report.html").unwrap(),
                media_type: "text/html".into(),
                size_bytes: 10,
            },
            metadata: ReportMetadata::default(),
        }
    }

    #[test]
    fn processing_runs_oldest_first_and_the_reports_are_placed() {
        let system = Fake::new(&[(A, meeting("GoogleMeet")), (B, meeting("ZoomWeb"))]);
        system.run();
        assert_eq!(system.calls(), calls(&[(1, A), (1, B), (2, A), (2, B)]));
        assert_eq!(*system.reports.borrow(), [A, B]);
        assert_eq!(system.notices.borrow().len(), 2);
        assert!(
            system
                .notices
                .borrow()
                .iter()
                .all(|notice| notice.starts_with("Minutes ready")),
            "{:?}",
            system.notices.borrow()
        );
        assert_eq!(system.awake.get(), 1);
    }

    #[test]
    fn transcription_only_runs_stage_1_once_and_announces_the_transcript() {
        let system = Fake::new(&[(A, meeting("GoogleMeet"))]);
        let transcript = "/jobs/.processing-v1/2026-11-26_10-00-00_GoogleMeet/asr/transcript.json";
        system.script(1, A, vec![Script::Outcome(Outcome::Done(transcript.into()))]);
        let reason = system.run_with_rules(rules_with_generate(false));
        assert_eq!(system.calls(), calls(&[(1, A)]));
        assert_eq!(system.entry(A).status, Status::Minutes);
        assert_eq!(*system.cleaned.borrow(), [A]);
        assert_eq!(
            *system.notices.borrow(),
            [format!("Transcript ready: {A} → {transcript}")]
        );
        assert_eq!(reason, "nothing waits");

        system.run_with_rules(rules_with_generate(false));
        assert_eq!(system.calls(), calls(&[(1, A)]));
        assert_eq!(system.notices.borrow().len(), 1);
    }

    #[test]
    fn turning_generation_on_makes_minutes_only_when_named() {
        let system = Fake::new(&[(A, meeting("GoogleMeet"))]);
        system.run_with_rules(rules_with_generate(false));
        assert_eq!(system.calls(), calls(&[(1, A)]));
        system.cached.borrow_mut().insert(A.into());

        system.run();
        assert_eq!(system.calls(), calls(&[(1, A)]));
        Runner::new(
            &system,
            rules(),
            Some(NamedRun {
                name: A.into(),
                redo: false,
            }),
        )
        .run()
        .unwrap();
        assert_eq!(system.calls(), calls(&[(1, A), (2, A)]));
        assert_eq!(*system.reports.borrow(), [A]);
    }

    #[test]
    fn transcription_only_does_not_scan_while_recording_when_only_minutes_wait() {
        let system = Fake::new(&[(A, meeting("GoogleMeet")), (B, meeting("ZoomWeb"))]);
        system
            .state
            .borrow_mut()
            .insert(A.into(), Entry::new(Status::Minutes, 1, 1.0, meeting("GoogleMeet")));
        system.recording_now.set(true);
        let reason = system.run_with_rules(rules_with_generate(false));
        assert_eq!(*system.probed.borrow(), Vec::<String>::new());
        assert_eq!(system.calls(), []);
        assert!(reason.contains("recording"), "{reason}");
    }

    #[test]
    fn transcription_only_still_delivers_a_waiting_report() {
        let system = Fake::new(&[(A, meeting("GoogleMeet"))]);
        let artifact = VerifiedArtifact {
            storage: RelativePath::new("verified").unwrap(),
            artifact: Artifact {
                filename: RelativePath::new("report.html").unwrap(),
                media_type: "text/html".into(),
                size_bytes: 10,
            },
            metadata: ReportMetadata::default(),
        };
        let entry = Entry {
            status: Status::Destination,
            delivery: Some(Delivery {
                artifact,
                route: None,
                placement: None,
            }),
            ..Entry::new(Status::Destination, 1, 1.0, meeting("GoogleMeet"))
        };
        system.state.borrow_mut().insert(A.into(), entry);
        system.run_with_rules(rules_with_generate(false));
        assert_eq!(system.calls(), []);
        assert_eq!(*system.reports.borrow(), [A]);
        assert_eq!(system.destinations_chosen.get(), 1);
        assert_eq!(system.entry(A).status, Status::Minutes);
        assert!(
            system
                .notices
                .borrow()
                .iter()
                .any(|notice| notice.starts_with("Minutes ready"))
        );
    }

    #[test]
    fn every_name_the_recorder_can_give_is_considered_and_intermediate_files_are_not() {
        let labels = [
            "Zoom",
            "Web--Meet-Zoom",
            "a-b-c-d-e-f-g-h-i",
            "réunion",
            "Meeting",
            "会議",
            "Zoom-2",
            "Zoom_2",
            "Web.Meet_a-b",
            "Team-(weekly),x",
            "a[b]{c},d",
        ];
        let valid: Vec<String> = labels
            .iter()
            .map(|label| format!("2026-11-26_10-00-00_{label}.mp4"))
            .collect();
        let files: Vec<(&str, Value)> = valid
            .iter()
            .map(|name| (name.as_str(), meeting("GoogleMeet")))
            .collect();
        let system = Fake::new(&files);
        system.reports.borrow_mut().extend(valid.iter().cloned());
        system.run();
        for name in &valid {
            assert!(system.state.borrow().contains_key(name), "{name} was not taken");
            assert_eq!(system.entry(name).status, Status::Minutes, "{name}");
        }
        assert!(
            !system
                .state
                .borrow()
                .contains_key("2026-11-26_10-00-00_GoogleMeet.merging.mp4")
        );
        assert_eq!(system.calls(), []);
        assert_eq!(*system.probed.borrow(), Vec::<String>::new());
    }

    #[test]
    fn other_files_are_not_taken_by_a_run_or_by_run_one() {
        let invalid = [
            "2026-11-26_10-00-00_GoogleMeet.merging.mp4",
            "2026-11-26_10-00-00_会議.merging.mp4",
            "2026-11-26_10-00-00_GoogleMeet.webm",
            "2026-11-26_10-00-00_GoogleMeet.MP4",
            "2026-11-26_10-00-00_.mp4",
            "2026-11-26_10-00-00_Zoom 2.mp4",
            "selftest.mp4",
        ];
        let system = Fake::new(&invalid.map(|name| (name, meeting("GoogleMeet"))));
        system.run();
        assert!(system.state.borrow().is_empty());
        assert_eq!(*system.probed.borrow(), Vec::<String>::new());
        for name in invalid {
            let only = Fake::new(&[(name, meeting("GoogleMeet"))]);
            Runner::new(
                &only,
                rules(),
                Some(NamedRun {
                    name: name.into(),
                    redo: false,
                }),
            )
            .run()
            .unwrap();
            assert!(only.state.borrow().is_empty(), "{name}");
            assert_eq!(*only.probed.borrow(), Vec::<String>::new(), "{name}");
        }
    }

    #[test]
    fn run_one_takes_a_recorder_name_with_unicode_or_a_suffix() {
        for name in [
            "2026-11-26_10-00-00_会議.mp4",
            "2026-11-26_10-00-00_Zoom-2.mp4",
            "2026-11-26_10-00-00_Zoom_2.mp4",
        ] {
            let system = Fake::new(&[(name, meeting("GoogleMeet"))]);
            Runner::new(
                &system,
                rules(),
                Some(NamedRun {
                    name: name.into(),
                    redo: false,
                }),
            )
            .run()
            .unwrap();
            assert_eq!(system.calls(), calls(&[(1, name), (2, name)]), "{name}");
        }
    }

    #[test]
    fn recordings_before_the_cutoff_and_those_that_do_not_qualify_are_left() {
        let system = Fake::new(&[
            (OLD, meeting("GoogleMeet")),
            (MANUAL, meeting("Manual")),
            (A, probe("GoogleMeet", 1, 1800.0)),
        ]);
        system.run();
        assert_eq!(system.calls(), []);
        assert!(!system.probed.borrow().iter().any(|n| n == OLD));
        assert_eq!(system.entry(MANUAL).status, Status::Skipped);
        assert_eq!(system.entry(A).status, Status::Skipped);
    }

    #[test]
    fn a_file_already_probed_is_not_probed_again() {
        let system = Fake::new(&[(MANUAL, meeting("Manual"))]);
        system.run();
        system.run();
        assert_eq!(*system.probed.borrow(), [MANUAL]);
    }

    #[test]
    fn a_recording_in_progress_stops_transcription_without_counting_an_attempt() {
        let system = Fake::new(&[(A, meeting("GoogleMeet"))]);
        system.script(1, A, vec![Script::StopIfRecording]);
        system.recording_from_call.set(Some(1));
        system.run();
        assert_eq!(system.calls(), calls(&[(1, A)]));
        let entry = system.entry(A);
        assert_eq!(
            (entry.status, entry.attempts, entry.running),
            (Status::Transcribe, 0, None)
        );

        system.recording_from_call.set(None);
        system.run();
        assert_eq!(system.calls(), calls(&[(1, A), (1, A), (2, A)]));
        assert_eq!(*system.reports.borrow(), [A]);
    }

    #[test]
    fn while_recording_minutes_proceed_and_transcription_waits() {
        let system = Fake::new(&[(A, meeting("GoogleMeet")), (B, meeting("ZoomWeb"))]);
        system.state.borrow_mut().insert(
            A.into(),
            Entry {
                manual_minutes: Some(false),
                ..Entry::new(Status::Minutes, 1, 1.0, meeting("GoogleMeet"))
            },
        );
        system.recording_now.set(true);
        system.run();
        assert_eq!(system.calls(), calls(&[(2, A)]));
        assert_eq!(system.entry(B).status, Status::Transcribe);
    }

    #[test]
    fn nothing_is_scanned_while_recording_when_no_minutes_wait() {
        let system = Fake::new(&[(A, meeting("GoogleMeet"))]);
        system.recording_now.set(true);
        let reason = system.run();
        assert_eq!(*system.probed.borrow(), Vec::<String>::new());
        assert!(reason.contains("recording"), "{reason}");
    }

    #[test]
    fn a_recording_with_its_report_does_not_count_as_waiting_minutes_while_recording() {
        let system = Fake::new(&[(A, meeting("GoogleMeet")), (B, meeting("ZoomWeb"))]);
        system
            .state
            .borrow_mut()
            .insert(A.into(), Entry::new(Status::Minutes, 1, 1.0, meeting("GoogleMeet")));
        system.reports.borrow_mut().push(A.into());
        system.recording_now.set(true);
        let reason = system.run();
        assert_eq!(*system.probed.borrow(), Vec::<String>::new());
        assert_eq!(reason, "a recording is being made and no minutes wait");
    }

    #[test]
    fn a_failure_is_retried_by_a_later_run_and_repeated_failures_hold_the_recording() {
        let system = Fake::new(&[(A, meeting("GoogleMeet"))]);
        system.script(
            2,
            A,
            (0..3).map(|_| failure("claude ended with error", false)).collect(),
        );
        system.run();
        assert_eq!(system.calls(), calls(&[(1, A), (2, A)]), "not retried in the same run");
        assert_eq!(system.entry(A).status, Status::Minutes);
        system.run();
        system.run();
        assert_eq!(system.calls(), calls(&[(1, A), (2, A), (2, A), (2, A)]));
        let entry = system.entry(A);
        assert_eq!((entry.status, entry.attempts), (Status::Held, 3));
        assert!(system.notices.borrow().iter().any(|n| n.contains("Minutes not made")));
    }

    #[test]
    fn running_out_of_budget_holds_the_recording_at_once() {
        let system = Fake::new(&[(A, meeting("GoogleMeet"))]);
        system.script(2, A, vec![failure("claude ended with error_max_budget_usd", true)]);
        system.run();
        let entry = system.entry(A);
        assert_eq!((entry.status, entry.attempts), (Status::Held, 1));
    }

    #[test]
    fn a_report_that_cannot_be_placed_retries_placement_without_regenerating() {
        let system = Fake::new(&[(A, meeting("GoogleMeet"))]);
        system.place_fails.set(true);
        system.run();
        assert_eq!(system.calls(), calls(&[(1, A), (2, A)]));
        let entry = system.entry(A);
        assert_eq!((entry.status, entry.attempts), (Status::Destination, 1));
        assert!(entry.reason.contains("could not place the report"), "{}", entry.reason);

        system.place_fails.set(false);
        system.run();
        assert_eq!(system.calls(), calls(&[(1, A), (2, A)]));
        assert_eq!(*system.reports.borrow(), [A]);
        assert_eq!(system.destinations_chosen.get(), 1);
    }

    #[test]
    fn a_placed_report_keeps_cleanup_pending_until_it_succeeds() {
        let system = Fake::new(&[(A, meeting("GoogleMeet"))]);
        system.cleanup_fails.set(true);
        system.run();
        assert_eq!(*system.reports.borrow(), [A]);
        let saved = system.entry(A);
        assert_eq!(saved.status, Status::Minutes);
        assert!(saved.published_delivery().is_some());

        system.cleanup_fails.set(false);
        system.run();
        assert!(system.entry(A).delivery.is_none());
        assert_eq!(system.calls(), calls(&[(1, A), (2, A)]));
        assert_eq!(*system.reports.borrow(), [A]);
    }

    #[test]
    fn an_error_in_a_stage_counts_as_a_failed_attempt() {
        let system = Fake::new(&[(A, meeting("GoogleMeet"))]);
        system.script(2, A, vec![Script::StopIfRecording]);
        system.run();
        let entry = system.entry(A);
        assert_eq!((entry.status, entry.attempts), (Status::Minutes, 1));
        assert!(entry.reason.starts_with("stage 2 raised"), "{}", entry.reason);
    }

    #[test]
    fn a_stage_left_running_by_an_earlier_run_counts_as_an_interrupted_attempt() {
        let system = Fake::new(&[(A, meeting("GoogleMeet"))]);
        let running = Entry {
            running: Some(1),
            ..Entry::new(Status::Transcribe, 1, 1.0, meeting("GoogleMeet"))
        };
        system.state.borrow_mut().insert(A.into(), running);
        system.recording_now.set(true); // keeps the run from processing, so the recovery itself shows
        system.run();
        let entry = system.entry(A);
        assert_eq!((entry.attempts, entry.running), (1, None));
        assert!(entry.reason.contains("interrupted"));
    }

    #[test]
    fn a_named_recording_is_processed_even_before_the_cutoff() {
        let system = Fake::new(&[(OLD, meeting("GoogleMeet")), (A, meeting("GoogleMeet"))]);
        Runner::new(
            &system,
            rules(),
            Some(NamedRun {
                name: OLD.into(),
                redo: false,
            }),
        )
        .run()
        .unwrap();
        assert_eq!(system.calls(), calls(&[(1, OLD), (2, OLD)]));
    }

    #[test]
    fn an_older_named_recording_can_finish_on_a_later_automatic_run() {
        let system = Fake::new(&[(OLD, meeting("GoogleMeet"))]);
        system.script(2, OLD, vec![failure("temporary generation error", false)]);
        Runner::new(
            &system,
            rules(),
            Some(NamedRun {
                name: OLD.into(),
                redo: false,
            }),
        )
        .run()
        .unwrap();
        system.run();
        assert_eq!(system.calls(), calls(&[(1, OLD), (2, OLD), (2, OLD)]));
        assert_eq!(*system.reports.borrow(), [OLD]);
    }

    #[test]
    fn a_skipped_recording_is_processed_when_named_whatever_its_app_and_length() {
        let system = Fake::new(&[(MANUAL, meeting("Manual")), (A, probe("GoogleMeet", 2, 288.0))]);
        system.run();
        assert_eq!(system.calls(), []);
        assert_eq!(system.entry(A).status, Status::Skipped);

        for name in [MANUAL, A] {
            Runner::new(
                &system,
                rules(),
                Some(NamedRun {
                    name: name.into(),
                    redo: false,
                }),
            )
            .run()
            .unwrap();
        }
        assert_eq!(system.calls(), calls(&[(1, MANUAL), (2, MANUAL), (1, A), (2, A)]));
        assert_eq!(*system.discarded.borrow(), [MANUAL, A]);
        assert_eq!(*system.reports.borrow(), [MANUAL, A]);
    }

    #[test]
    fn a_named_recording_without_two_tracks_stays_skipped() {
        let system = Fake::new(&[(A, probe("GoogleMeet", 1, 1800.0))]);
        Runner::new(
            &system,
            rules(),
            Some(NamedRun {
                name: A.into(),
                redo: false,
            }),
        )
        .run()
        .unwrap();
        assert_eq!(system.calls(), []);
        assert_eq!(system.entry(A).status, Status::Skipped);
    }

    #[test]
    fn a_recording_with_a_report_is_not_touched() {
        let system = Fake::new(&[(A, meeting("GoogleMeet"))]);
        system.reports.borrow_mut().push(A.into());
        system.run();
        assert_eq!(system.calls(), []);
        assert_eq!(*system.probed.borrow(), Vec::<String>::new());
    }

    #[test]
    fn a_new_recording_starts_from_an_empty_job_folder_and_a_skipped_one_is_left() {
        let system = Fake::new(&[(A, meeting("GoogleMeet")), (MANUAL, meeting("Manual"))]);
        system.run();
        assert_eq!(*system.discarded.borrow(), [A]);
        assert_eq!(system.calls(), calls(&[(1, A), (2, A)]));
    }

    #[test]
    fn a_recording_that_changed_after_stage_2_starts_again_from_an_empty_job_folder() {
        let system = Fake::new(&[(A, meeting("GoogleMeet"))]);
        // Stage 2 failed on the file as it was, 2 bytes long; the fake's file is now 1 byte.
        let earlier = Entry {
            attempts: 1,
            ..Entry::new(Status::Minutes, 2, 1.0, meeting("GoogleMeet"))
        };
        system.state.borrow_mut().insert(A.into(), earlier);
        system.run();
        assert_eq!(*system.discarded.borrow(), [A]);
        assert_eq!(system.calls(), calls(&[(1, A), (2, A)]));
    }

    #[test]
    fn a_known_recording_keeps_its_job_folder() {
        let system = Fake::new(&[(A, meeting("GoogleMeet"))]);
        system
            .state
            .borrow_mut()
            .insert(A.into(), Entry::new(Status::Transcribe, 1, 1.0, meeting("GoogleMeet")));
        system.run();
        assert_eq!(*system.discarded.borrow(), Vec::<String>::new());
        assert_eq!(system.calls(), calls(&[(1, A), (2, A)]));
    }

    #[test]
    fn a_job_folder_that_cannot_be_emptied_keeps_stage_1_from_starting() {
        let system = Fake::new(&[(A, meeting("GoogleMeet"))]);
        system.discard_fails.set(true);
        system.run();
        assert_eq!(system.calls(), []);
        assert!(!system.state.borrow().contains_key(A));

        system.discard_fails.set(false);
        system.run();
        assert_eq!(system.calls(), calls(&[(1, A), (2, A)]));
    }

    #[test]
    fn completed_reports_do_not_regenerate_after_moves_or_config_changes() {
        // Adopted adjacent report, then the destination is switched and the old HTML removed.
        let system = Fake::new(&[(A, meeting("GoogleMeet"))]);
        system.reports.borrow_mut().push(A.into());
        system.run();
        assert_eq!(system.calls(), []);
        assert!(system.probed.borrow().is_empty());
        let entry = system.entry(A);
        assert_eq!(entry.status, Status::Minutes);
        assert!(entry.placed.is_none());
        let completion = entry.completed.clone().unwrap();
        assert_eq!(
            (
                completion.destination.as_str(),
                completion.root.as_deref(),
                completion.path.as_str(),
                completion.at.as_deref()
            ),
            (
                RECORDINGS,
                Some("/r"),
                "2026-11-26_10-00-00_GoogleMeet.html",
                Some("2026-11-26T10:05:00")
            )
        );
        system.remove_report_at("/r", &decide::report_name(A));
        system.bundled.set(false);
        system.run();
        assert_eq!(system.calls(), []);
        assert!(system.probed.borrow().is_empty());
        assert_eq!(
            report_status(&system, system.entry(A).completed.as_ref().unwrap()),
            ReportStatus::Missing
        );

        // An unknown recording with an adjacent HTML is adopted before cutoff and app checks.
        let manual = Fake::new(&[(MANUAL, meeting("Manual")), (OLD, meeting("GoogleMeet"))]);
        manual.reports.borrow_mut().push(MANUAL.into());
        manual.reports.borrow_mut().push(OLD.into());
        manual.run();
        assert!(manual.entry(MANUAL).completed.is_some());
        assert!(manual.entry(OLD).completed.is_some());
        assert_eq!(manual.calls(), []);

        // A deleted custom report and a repointed or disconnected destination never regenerate.
        let custom = Fake::new(&[(A, meeting("GoogleMeet"))]);
        custom.add_destination("archive", "/a");
        custom.route(
            A,
            Route {
                destination: "archive".into(),
                path: RelativePath::new("minutes.html").unwrap(),
            },
        );
        custom.run();
        assert_eq!(custom.calls(), calls(&[(1, A), (2, A)]));
        assert_eq!(custom.destinations_chosen.get(), 1);
        let archived = custom.entry(A);
        assert_eq!(archived.status, Status::Done);
        assert_eq!(archived.completed.as_ref().unwrap().root.as_deref(), Some("/a"));
        assert_eq!(archived.placed.as_ref().unwrap().destination, "archive");
        assert!(custom.reports_at("/a", "minutes.html"));
        let completion = archived.completed.clone();
        custom.remove_report_at("/a", "minutes.html");
        custom.run();
        assert_eq!(custom.calls(), calls(&[(1, A), (2, A)]));
        assert_eq!(custom.entry(A).completed, completion);
        assert_eq!(
            report_status(&custom, completion.as_ref().unwrap()),
            ReportStatus::Missing
        );
        custom.add_destination("archive", "/b");
        custom.add_report_at("/a", "minutes.html");
        custom.run();
        assert_eq!(custom.calls(), calls(&[(1, A), (2, A)]));
        assert!(!custom.reports_at("/b", "minutes.html"));
        assert_eq!(
            report_status(&custom, completion.as_ref().unwrap()),
            ReportStatus::Placed
        );
        assert_eq!(custom.entry(A).completed, completion);
        custom.available_roots.borrow_mut().remove("/a");
        assert_eq!(
            report_status(&custom, completion.as_ref().unwrap()),
            ReportStatus::Unavailable
        );
        custom.run();
        assert_eq!(custom.calls(), calls(&[(1, A), (2, A)]));
        assert_eq!(custom.entry(A).completed, completion);

        // A completion is saved before cleanup, and cleanup retries without generating again.
        let cleanup = Fake::new(&[(A, meeting("GoogleMeet"))]);
        cleanup.cleanup_fails.set(true);
        cleanup.run();
        assert_eq!(cleanup.calls(), calls(&[(1, A), (2, A)]));
        let saved = cleanup.entry(A);
        assert!(saved.completed.is_some());
        assert!(saved.delivery.is_some());
        let before_completion = saved.completed.clone();
        cleanup.cleanup_fails.set(false);
        cleanup.run();
        assert_eq!(cleanup.calls(), calls(&[(1, A), (2, A)]));
        assert!(cleanup.entry(A).delivery.is_none());
        assert_eq!(cleanup.entry(A).completed, before_completion);
        assert!(cleanup.reports_at("/r", &decide::report_name(A)));

        // An interrupted delivery whose report link already exists is reconciled without generation.
        let recovered = Fake::new(&[(A, meeting("GoogleMeet"))]);
        recovered.add_destination("archive", "/a");
        let route = Route {
            destination: "archive".into(),
            path: RelativePath::new("minutes.html").unwrap(),
        };
        recovered.add_report_at("/a", "minutes.html");
        let entry = Entry {
            status: Status::Destination,
            running: Some(3),
            delivery: Some(Delivery {
                artifact: artifact(),
                route: Some(route.clone()),
                placement: Some(Placement {
                    root: "/a".into(),
                    make_parents: false,
                    copy: None,
                }),
            }),
            ..Entry::new(Status::Destination, 1, 1.0, meeting("GoogleMeet"))
        };
        recovered.state.borrow_mut().insert(A.into(), entry);
        recovered.run();
        assert_eq!(recovered.calls(), []);
        let placed = recovered.entry(A);
        assert_eq!(placed.status, Status::Done);
        assert!(placed.delivery.is_none());
        assert_eq!(placed.completed.as_ref().unwrap().root.as_deref(), Some("/a"));
        assert_eq!(placed.completed.as_ref().unwrap().path.as_str(), "minutes.html");
        assert_eq!(placed.placed.as_ref(), Some(&route));

        // The state file written by 460dbd6 is read and upgraded on the next scan.
        let old = Fake::new(&[(A, meeting("GoogleMeet")), (B, meeting("ZoomWeb"))]);
        old.add_destination("archive", "/a");
        old.add_report_at("/a", "minutes.html");
        let text = r#"{"recordings":{"2026-11-26_10-00-00_GoogleMeet.mp4":{"status":"done","size":1,"mtime":1.0,"attempts":0,"running":null,"reason":"","probe":{"duration_sec":1800.0},"placed":{"destination":"archive","path":"minutes.html"}},"2026-11-26_11-00-00_ZoomWeb.mp4":{"status":"done","size":1,"mtime":1.0}}}"#;
        *old.state.borrow_mut() = state::parse(text).unwrap();
        old.run();
        assert_eq!(old.calls(), []);
        let upgraded = old.entry(A);
        assert_eq!(upgraded.status, Status::Done);
        assert!(upgraded.placed.is_some());
        let completion = upgraded.completed.clone().unwrap();
        assert_eq!(
            (
                completion.destination.as_str(),
                completion.root.as_deref(),
                completion.path.as_str(),
                completion.at.as_deref()
            ),
            ("archive", Some("/a"), "minutes.html", None)
        );
        assert_eq!(report_status(&old, &completion), ReportStatus::Placed);
        let missing = old.entry(B).completed.clone().unwrap();
        assert_eq!(missing.root, None);
        assert_eq!(report_status(&old, &missing), ReportStatus::Unavailable);
        old.remove_report_at("/a", "minutes.html");
        old.run();
        assert_eq!(old.calls(), []);
        assert_eq!(
            report_status(&old, &old.entry(A).completed.clone().unwrap()),
            ReportStatus::Missing
        );

        // Redo refuses an unknown completion, a present report and an unreachable location.
        let unknown = Fake::new(&[(A, meeting("GoogleMeet"))]);
        let error = Runner::new(
            &unknown,
            rules(),
            Some(NamedRun {
                name: A.into(),
                redo: true,
            }),
        )
        .run()
        .unwrap_err();
        assert!(error.to_string().contains("no finished minutes"), "{error}");
        assert_eq!(unknown.calls(), []);

        let present = Fake::new(&[(A, meeting("GoogleMeet"))]);
        present.add_destination("archive", "/a");
        present.route(
            A,
            Route {
                destination: "archive".into(),
                path: RelativePath::new("minutes.html").unwrap(),
            },
        );
        present.run();
        let before = present.calls();
        let error = Runner::new(
            &present,
            rules(),
            Some(NamedRun {
                name: A.into(),
                redo: true,
            }),
        )
        .run()
        .unwrap_err();
        assert!(error.to_string().contains("move or delete"), "{error}");
        assert_eq!(present.calls(), before);
        present.remove_report_at("/a", "minutes.html");
        present.available_roots.borrow_mut().remove("/a");
        let error = Runner::new(
            &present,
            rules(),
            Some(NamedRun {
                name: A.into(),
                redo: true,
            }),
        )
        .run()
        .unwrap_err();
        assert!(error.to_string().contains("unavailable"), "{error}");
        assert_eq!(present.calls(), before);

        // Deleting the report at the untouched default place still recreates it with cached ASR.
        let default = Fake::new(&[(A, meeting("GoogleMeet"))]);
        default.cached.borrow_mut().insert(A.into());
        default.run();
        assert_eq!(default.calls(), calls(&[(1, A), (2, A)]));
        default.remove_report_at("/r", &decide::report_name(A));
        default.run();
        assert_eq!(default.calls(), calls(&[(1, A), (2, A), (2, A)]));
        assert!(default.reports_at("/r", &decide::report_name(A)));

        // A legacy marker adopted without a usable probe uses the ordinary fresh scan when deleted.
        let adopted = Fake::new(&[(A, meeting("GoogleMeet"))]);
        adopted.reports.borrow_mut().push(A.into());
        adopted.run();
        assert_eq!(adopted.calls(), []);
        assert!(adopted.entry(A).probe.as_object().unwrap().is_empty());
        adopted.remove_report_at("/r", &decide::report_name(A));
        adopted.run();
        assert_eq!(adopted.calls(), calls(&[(1, A), (2, A)]));
        assert!(adopted.reports_at("/r", &decide::report_name(A)));

        // A determinable new target that already holds another file is preserved and stops redo.
        let collision = Fake::new(&[(A, meeting("GoogleMeet"))]);
        collision.add_destination("archive", "/a");
        collision.route(
            A,
            Route {
                destination: "archive".into(),
                path: RelativePath::new("minutes.html").unwrap(),
            },
        );
        collision.run();
        collision.remove_report_at("/a", "minutes.html");
        collision.reports.borrow_mut().push(A.into());
        let before = collision.calls();
        let error = Runner::new(
            &collision,
            rules(),
            Some(NamedRun {
                name: A.into(),
                redo: true,
            }),
        )
        .run()
        .unwrap_err();
        assert!(error.to_string().contains("already exists"), "{error}");
        assert_eq!(collision.calls(), before);
        assert!(collision.reports_at("/r", &decide::report_name(A)));

        // A changed recording with an already-present adjacent HTML does not replace it.
        let newer = Fake::new(&[(A, meeting("GoogleMeet"))]);
        newer.reports.borrow_mut().push(A.into());
        newer.run();
        newer.stats.borrow_mut().insert(A.into(), (2, 2.0));
        newer.run();
        assert_eq!(newer.calls(), []);
        let updated = newer.entry(A);
        assert_eq!((updated.size, updated.mtime), (2, 2.0));
        assert!(updated.completed.is_some());
        assert!(newer.reports_at("/r", &decide::report_name(A)));
    }

    #[test]
    fn an_unavailable_destination_waits_without_an_attempt() {
        let system = Fake::new(&[(A, meeting("GoogleMeet")), (B, meeting("ZoomWeb"))]);
        system.add_destination("archive", "/a");
        system.available_roots.borrow_mut().remove("/a");
        system.route(
            A,
            Route {
                destination: "archive".into(),
                path: RelativePath::new("minutes-a.html").unwrap(),
            },
        );
        system.run();
        assert_eq!(system.calls(), calls(&[(1, A), (1, B), (2, A), (2, B)]));
        let waiting = system.entry(A);
        assert_eq!(
            (waiting.status, waiting.attempts, waiting.running),
            (Status::Destination, 0, None)
        );
        assert!(waiting.delivery.is_some());
        assert!(waiting.delivery.as_ref().unwrap().route.is_some());
        assert!(waiting.completed.is_none());
        let done = system.entry(B);
        assert_eq!(done.status, Status::Minutes);
        assert!(done.completed.is_some());
        assert!(system.reports_at("/r", &decide::report_name(B)));
        assert!(!system.reports_at("/a", "minutes-a.html"));

        system.run();
        assert_eq!(system.calls(), calls(&[(1, A), (1, B), (2, A), (2, B)]));
        let still = system.entry(A);
        assert_eq!((still.status, still.attempts), (Status::Destination, 0));
        assert!(still.delivery.is_some());

        system.available_roots.borrow_mut().insert("/a".into());
        system.run();
        assert_eq!(system.calls(), calls(&[(1, A), (1, B), (2, A), (2, B)]));
        let placed = system.entry(A);
        assert_eq!(placed.status, Status::Done);
        assert_eq!(placed.attempts, 0);
        assert_eq!(placed.completed.as_ref().unwrap().root.as_deref(), Some("/a"));
        assert!(system.reports_at("/a", "minutes-a.html"));
        assert_eq!(system.entry(B).completed, done.completed);

        // A pinned root is not retargeted by editing its destination ID.
        let pinned = Fake::new(&[(A, meeting("GoogleMeet"))]);
        pinned.add_destination("archive", "/a");
        pinned.available_roots.borrow_mut().remove("/a");
        let route = Route {
            destination: "archive".into(),
            path: RelativePath::new("minutes.html").unwrap(),
        };
        let entry = Entry {
            status: Status::Destination,
            delivery: Some(Delivery {
                artifact: artifact(),
                route: Some(route),
                placement: Some(Placement {
                    root: "/a".into(),
                    make_parents: false,
                    copy: None,
                }),
            }),
            ..Entry::new(Status::Destination, 1, 1.0, meeting("GoogleMeet"))
        };
        pinned.state.borrow_mut().insert(A.into(), entry);
        pinned.add_destination("archive", "/b");
        pinned.run();
        assert_eq!(pinned.calls(), []);
        assert_eq!(pinned.entry(A).attempts, 0);
        assert_eq!(
            pinned
                .entry(A)
                .delivery
                .as_ref()
                .unwrap()
                .placement
                .as_ref()
                .unwrap()
                .root,
            "/a"
        );
        assert!(!pinned.reports_at("/b", "minutes.html"));
        pinned.available_roots.borrow_mut().insert("/a".into());
        pinned.run();
        assert_eq!(pinned.calls(), []);
        assert!(pinned.reports_at("/a", "minutes.html"));
        assert!(!pinned.reports_at("/b", "minutes.html"));
        assert_eq!(pinned.entry(A).completed.as_ref().unwrap().root.as_deref(), Some("/a"));

        // For a known bundled route, an unavailable root stops generation before a paid attempt.
        let preflight = Fake::new(&[(A, meeting("GoogleMeet"))]);
        preflight.available_roots.borrow_mut().remove("/r");
        preflight.run();
        assert_eq!(preflight.calls(), calls(&[(1, A)]));
        let waiting = preflight.entry(A);
        assert_eq!(
            (waiting.status, waiting.attempts, waiting.running),
            (Status::Minutes, 0, None)
        );
        preflight.available_roots.borrow_mut().insert("/r".into());
        preflight.run();
        assert_eq!(preflight.calls(), calls(&[(1, A), (2, A)]));
        assert!(preflight.reports_at("/r", &decide::report_name(A)));
    }

    #[test]
    fn redo_makes_the_report_again_with_current_settings_and_waits_for_a_named_retry() {
        // A finished report can be redone at a moved destination with cached stage 1 inputs.
        let moved = Fake::new(&[(A, meeting("GoogleMeet"))]);
        moved.add_destination("archive", "/a");
        moved.cached.borrow_mut().insert(A.into());
        moved.route(
            A,
            Route {
                destination: "archive".into(),
                path: RelativePath::new("minutes.html").unwrap(),
            },
        );
        moved.run();
        assert_eq!(moved.calls(), calls(&[(1, A), (2, A)]));
        moved.remove_report_at("/a", "minutes.html");
        moved.add_report_at("/a", "kept.html");
        moved.route(
            A,
            Route {
                destination: "archive".into(),
                path: RelativePath::new("new.html").unwrap(),
            },
        );
        moved.add_destination("archive", "/b");
        {
            let mut state = moved.state.borrow_mut();
            let entry = state.get_mut(A).unwrap();
            entry.attempts = 2;
            entry.reason = "old failure".into();
        }
        Runner::new(
            &moved,
            rules(),
            Some(NamedRun {
                name: A.into(),
                redo: true,
            }),
        )
        .run()
        .unwrap();
        assert_eq!(moved.calls(), calls(&[(1, A), (2, A), (2, A)]));
        let entry = moved.entry(A);
        assert_eq!(entry.attempts, 0);
        assert_eq!(entry.reason, "");
        assert_eq!(entry.completed.as_ref().unwrap().root.as_deref(), Some("/b"));
        assert_eq!(entry.completed.as_ref().unwrap().path.as_str(), "new.html");
        assert!(moved.reports_at("/b", "new.html"));
        assert!(moved.reports_at("/a", "kept.html"));
        assert!(!moved.reports_at("/a", "minutes.html"));

        // A failed redo retries only when named, not on an automatic run.
        let retry = Fake::new(&[(A, meeting("GoogleMeet"))]);
        retry.add_destination("archive", "/a");
        retry.cached.borrow_mut().insert(A.into());
        retry.route(
            A,
            Route {
                destination: "archive".into(),
                path: RelativePath::new("minutes.html").unwrap(),
            },
        );
        retry.run();
        retry.remove_report_at("/a", "minutes.html");
        retry.script(2, A, vec![failure("temporary generation error", false)]);
        Runner::new(
            &retry,
            rules(),
            Some(NamedRun {
                name: A.into(),
                redo: true,
            }),
        )
        .run()
        .unwrap();
        let failed = retry.calls();
        assert_eq!(failed, calls(&[(1, A), (2, A), (2, A)]));
        let entry = retry.entry(A);
        assert_eq!((entry.status, entry.attempts), (Status::Minutes, 1));
        assert!(entry.completed.is_none());
        assert_eq!(entry.manual_minutes, Some(true));
        retry.run();
        assert_eq!(retry.calls(), failed);
        assert!(!retry.reports_at("/a", "minutes.html"));
        Runner::new(
            &retry,
            rules(),
            Some(NamedRun {
                name: A.into(),
                redo: false,
            }),
        )
        .run()
        .unwrap();
        assert_eq!(retry.calls(), calls(&[(1, A), (2, A), (2, A), (2, A)]));
        assert!(retry.reports_at("/a", "minutes.html"));
        assert!(retry.entry(A).completed.is_some());

        // Without safe cached stage 1 inputs, both job layouts are discarded before fresh transcription.
        let fresh = Fake::new(&[(A, meeting("GoogleMeet"))]);
        fresh.add_destination("archive", "/a");
        let route = Route {
            destination: "archive".into(),
            path: RelativePath::new("minutes.html").unwrap(),
        };
        fresh.route(A, route.clone());
        let entry = Entry {
            status: Status::Done,
            placed: Some(route.clone()),
            completed: Some(Completion {
                destination: "archive".into(),
                root: Some("/a".into()),
                path: route.path.clone(),
                at: Some("2026-11-26T10:05:00".into()),
            }),
            ..Entry::new(Status::Done, 1, 1.0, meeting("GoogleMeet"))
        };
        fresh.state.borrow_mut().insert(A.into(), entry);
        Runner::new(
            &fresh,
            rules(),
            Some(NamedRun {
                name: A.into(),
                redo: true,
            }),
        )
        .run()
        .unwrap();
        assert_eq!(*fresh.discarded.borrow(), [A]);
        assert_eq!(fresh.calls(), calls(&[(1, A), (2, A)]));
        assert!(fresh.reports_at("/a", "minutes.html"));
        assert!(fresh.entry(A).completed.is_some());
    }

    #[test]
    fn a_pre_since_adopted_report_is_not_generated_after_deletion() {
        let system = Fake::new(&[(OLD, meeting("GoogleMeet"))]);
        system.reports.borrow_mut().push(OLD.into());
        system.run();
        assert_eq!(system.calls(), []);
        assert!(system.entry(OLD).completed.is_some());
        assert!(system.probed.borrow().is_empty());

        system.remove_report_at("/r", &decide::report_name(OLD));
        system.run();
        assert_eq!(system.calls(), []);
        assert!(system.probed.borrow().is_empty());
        let entry = system.entry(OLD);
        assert_eq!(entry.status, Status::Minutes);
        assert!(entry.completed.is_some());
        assert!(!system.reports_at("/r", &decide::report_name(OLD)));

        // A recording the runner processed itself is made again regardless of the cutoff.
        let processed = Fake::new(&[(OLD, meeting("GoogleMeet"))]);
        processed.cached.borrow_mut().insert(OLD.into());
        Runner::new(
            &processed,
            rules(),
            Some(NamedRun {
                name: OLD.into(),
                redo: false,
            }),
        )
        .run()
        .unwrap();
        assert_eq!(processed.calls(), calls(&[(1, OLD), (2, OLD)]));
        processed.remove_report_at("/r", &decide::report_name(OLD));
        processed.run();
        assert_eq!(processed.calls(), calls(&[(1, OLD), (2, OLD), (2, OLD)]));
        assert!(processed.reports_at("/r", &decide::report_name(OLD)));
    }

    #[test]
    fn a_held_completed_report_stays_held_when_its_cache_is_gone() {
        let system = Fake::new(&[(A, meeting("GoogleMeet"))]);
        system.cached.borrow_mut().insert(A.into());
        system.run();
        assert_eq!(system.calls(), calls(&[(1, A), (2, A)]));

        system.remove_report_at("/r", &decide::report_name(A));
        system.script(2, A, vec![failure("claude ended with error_max_budget_usd", true)]);
        system.run();
        assert_eq!(system.calls(), calls(&[(1, A), (2, A), (2, A)]));
        let held = system.entry(A);
        assert_eq!((held.status, held.attempts), (Status::Held, 1));
        assert!(held.completed.is_some());

        let before = system.calls();
        system.cached.borrow_mut().clear();
        system.run();
        assert_eq!(system.calls(), before);
        let still = system.entry(A);
        assert_eq!((still.status, still.attempts), (Status::Held, 1));
        assert!(still.completed.is_some());
        assert!(!system.reports_at("/r", &decide::report_name(A)));

        // Explicit redo is still accepted for the held completion.
        Runner::new(
            &system,
            rules(),
            Some(NamedRun {
                name: A.into(),
                redo: true,
            }),
        )
        .run()
        .unwrap();
        assert_eq!(system.calls(), calls(&[(1, A), (2, A), (2, A), (1, A), (2, A)]));
        assert!(system.reports_at("/r", &decide::report_name(A)));
    }

    #[test]
    fn transcription_only_backlog_waits_for_a_named_run() {
        // Two transcribed-only recordings stay deferred after generation is enabled; a new recording is made.
        let mut backlog = Fake::new(&[(A, meeting("GoogleMeet")), (B, meeting("ZoomWeb"))]);
        backlog.run_with_rules(rules_with_generate(false));
        assert_eq!(backlog.calls(), calls(&[(1, A), (1, B)]));
        assert_eq!(backlog.entry(A).manual_minutes, Some(true));
        assert_eq!(backlog.entry(B).manual_minutes, Some(true));
        backlog.cached.borrow_mut().insert(A.into());
        backlog.cached.borrow_mut().insert(B.into());

        backlog.files.insert(C.into(), meeting("GoogleMeet"));
        backlog.run();
        assert_eq!(backlog.calls(), calls(&[(1, A), (1, B), (1, C), (2, C)]));
        assert_eq!(backlog.entry(A).manual_minutes, Some(true));
        assert_eq!(backlog.entry(B).manual_minutes, Some(true));
        assert_eq!(backlog.entry(C).manual_minutes, Some(false));
        assert_eq!(*backlog.reports.borrow(), [C]);

        // A failed named generation waits for another named run; an automatic run does not retry it.
        backlog.script(2, B, vec![failure("temporary generation error", false)]);
        Runner::new(
            &backlog,
            rules(),
            Some(NamedRun {
                name: B.into(),
                redo: false,
            }),
        )
        .run()
        .unwrap();
        assert_eq!(backlog.calls(), calls(&[(1, A), (1, B), (1, C), (2, C), (2, B)]));
        let failed = backlog.entry(B);
        assert_eq!(
            (failed.status, failed.attempts, failed.manual_minutes),
            (Status::Minutes, 1, Some(true))
        );
        assert!(!backlog.reports_at("/r", &decide::report_name(B)));

        backlog.run();
        assert_eq!(backlog.calls(), calls(&[(1, A), (1, B), (1, C), (2, C), (2, B)]));
        Runner::new(
            &backlog,
            rules(),
            Some(NamedRun {
                name: B.into(),
                redo: false,
            }),
        )
        .run()
        .unwrap();
        assert_eq!(
            backlog.calls(),
            calls(&[(1, A), (1, B), (1, C), (2, C), (2, B), (2, B)])
        );
        assert!(backlog.reports_at("/r", &decide::report_name(B)));

        // The old one makes its minutes from the kept transcript when named, without transcribing again.
        Runner::new(
            &backlog,
            rules(),
            Some(NamedRun {
                name: A.into(),
                redo: false,
            }),
        )
        .run()
        .unwrap();
        assert_eq!(
            backlog.calls(),
            calls(&[(1, A), (1, B), (1, C), (2, C), (2, B), (2, B), (2, A)])
        );
        assert!(backlog.reports_at("/r", &decide::report_name(A)));

        // Missing stage-1 inputs are rebuilt from a clean job, never on what stage 2 wrote there.
        let missing = Fake::new(&[(A, meeting("GoogleMeet"))]);
        let entry = Entry {
            manual_minutes: Some(true),
            ..Entry::new(Status::Minutes, 1, 1.0, meeting("GoogleMeet"))
        };
        missing.state.borrow_mut().insert(A.into(), entry);
        missing.dirty.borrow_mut().insert(A.into());
        Runner::new(
            &missing,
            rules(),
            Some(NamedRun {
                name: A.into(),
                redo: false,
            }),
        )
        .run()
        .unwrap();
        assert_eq!(*missing.discarded.borrow(), [A]);
        assert_eq!(missing.calls(), calls(&[(1, A), (2, A)]));
        let rebuilt = missing.entry(A);
        assert_eq!(rebuilt.status, Status::Minutes);
        assert_eq!(rebuilt.manual_minutes, Some(true));
        assert!(rebuilt.completed.is_some());
        assert!(missing.reports_at("/r", &decide::report_name(A)));

        // A 460dbd6 state with generation already on migrates an untouched minutes entry, not a known retry.
        let legacy = Fake::new(&[
            (A, meeting("GoogleMeet")),
            (B, meeting("ZoomWeb")),
            (C, meeting("GoogleMeet")),
        ]);
        let old_state = json!({
            "recordings": {
                A: {"status": "minutes", "size": 1, "mtime": 1.0, "attempts": 0, "running": null,
                    "reason": "", "probe": meeting("GoogleMeet")},
                B: {"status": "minutes", "size": 1, "mtime": 1.0, "attempts": 1, "running": null,
                    "reason": "failed earlier", "probe": meeting("ZoomWeb")},
                C: {"status": "minutes", "size": 1, "mtime": 1.0, "attempts": 0, "running": 2,
                    "reason": "", "probe": meeting("GoogleMeet")}
            }
        });
        *legacy.state.borrow_mut() = state::parse(&old_state.to_string()).unwrap();
        legacy.cached.borrow_mut().insert(A.into());
        legacy.run();
        assert_eq!(legacy.calls(), calls(&[(2, B), (2, C)]));
        assert_eq!(legacy.entry(A).manual_minutes, Some(true));
        assert_eq!(legacy.entry(B).manual_minutes, None);
        assert_eq!(legacy.entry(C).manual_minutes, None);
        assert!(!legacy.reports_at("/r", &decide::report_name(A)));
        assert!(legacy.reports_at("/r", &decide::report_name(B)));
        assert!(legacy.reports_at("/r", &decide::report_name(C)));

        // With generation off the migration still happens before a recording pauses the run.
        let paused = Fake::new(&[(A, meeting("GoogleMeet"))]);
        *paused.state.borrow_mut() = state::parse(&old_state.to_string()).unwrap();
        paused.recording_now.set(true);
        let reason = paused.run_with_rules(rules_with_generate(false));
        assert!(reason.contains("recording"), "{reason}");
        assert_eq!(paused.calls(), []);
        assert_eq!(paused.entry(A).manual_minutes, Some(true));

        // A delivery of already generated minutes finishes placement with generation off.
        let delivery = Fake::new(&[(A, meeting("GoogleMeet"))]);
        delivery.add_destination("archive", "/a");
        let route = Route {
            destination: "archive".into(),
            path: RelativePath::new("minutes.html").unwrap(),
        };
        let entry = Entry {
            status: Status::Destination,
            manual_minutes: Some(true),
            delivery: Some(Delivery {
                artifact: artifact(),
                route: Some(route),
                placement: None,
            }),
            ..Entry::new(Status::Destination, 1, 1.0, meeting("GoogleMeet"))
        };
        delivery.state.borrow_mut().insert(A.into(), entry);
        delivery.run_with_rules(rules_with_generate(false));
        assert_eq!(delivery.calls(), []);
        assert!(delivery.reports_at("/a", "minutes.html"));
        let placed = delivery.entry(A);
        assert_eq!(placed.status, Status::Done);
        assert_eq!(placed.completed.as_ref().unwrap().root.as_deref(), Some("/a"));
    }

    #[test]
    fn review_probe_legacy_adjacent_report_deleted_after_upgrade() {
        let system = Fake::new(&[(A, meeting("GoogleMeet"))]);
        let old_state = json!({"recordings": {A: {"status": "minutes", "size": 1, "mtime": 1.0, "attempts": 0,
            "running": null, "reason": "", "probe": meeting("GoogleMeet")}}});
        *system.state.borrow_mut() = state::parse(&old_state.to_string()).unwrap();
        system.reports.borrow_mut().push(A.into());
        system.cached.borrow_mut().insert(A.into());
        system.run();
        system.reports.borrow_mut().clear();
        system.run();
        assert_eq!(system.calls(), calls(&[(2, A)]));
    }

    #[test]
    fn copy_recording_places_a_copy_after_the_report_and_cleans_up_both_receipts() {
        let system = Fake::new(&[(A, meeting("GoogleMeet"))]);
        system.add_destination("archive", "/a");
        system.route(
            A,
            Route {
                destination: "archive".into(),
                path: RelativePath::new("minutes.html").unwrap(),
            },
        );
        system.copy_recording.set(true);
        system.cleanup_fails.set(true);
        system.run();
        assert_eq!(system.calls(), calls(&[(1, A), (2, A)]));
        assert!(system.reports_at("/a", "minutes.html"));
        assert!(system.copies.borrow().contains(&("/a".to_string(), A.to_string())));
        let entry = system.entry(A);
        assert_eq!(entry.status, Status::Done);
        assert!(entry.completed.is_some());
        let placement = entry
            .delivery
            .as_ref()
            .and_then(|delivery| delivery.placement.as_ref())
            .expect("cleanup pending keeps the placement");
        assert_eq!(placement.root, "/a");
        let copy = placement.copy.as_ref().expect("planned copy");
        assert!(copy.placed);
        assert_eq!(copy.path.as_str(), A);
        assert_eq!(system.notices.borrow().len(), 1);

        system.cleanup_fails.set(false);
        system.run();
        assert_eq!(system.calls(), calls(&[(1, A), (2, A)]));
        assert!(system.entry(A).delivery.is_none());
        assert_eq!(system.notices.borrow().len(), 1);
    }

    #[test]
    fn a_copy_collision_keeps_the_completed_report_and_resumes_without_generating() {
        let system = Fake::new(&[(A, meeting("GoogleMeet"))]);
        system.add_destination("archive", "/a");
        system.route(
            A,
            Route {
                destination: "archive".into(),
                path: RelativePath::new("minutes.html").unwrap(),
            },
        );
        system.copy_recording.set(true);
        system.copy_fails.set(true);
        system.run();
        assert_eq!(system.calls(), calls(&[(1, A), (2, A)]));
        let failed = system.entry(A);
        assert_eq!(failed.status, Status::Done);
        assert_eq!(failed.attempts, 1);
        assert!(
            failed.reason.contains("could not place the recording copy"),
            "{}",
            failed.reason
        );
        let completion = failed.completed.clone().expect("report completion kept");
        let delivery = failed.delivery.clone().expect("pending copy kept");
        assert!(!delivery.placement.as_ref().unwrap().copy.as_ref().unwrap().placed);
        assert!(system.copies.borrow().is_empty());

        system.copy_fails.set(false);
        system.run();
        assert_eq!(system.calls(), calls(&[(1, A), (2, A)]));
        let entry = system.entry(A);
        assert_eq!(
            (entry.status, entry.attempts, entry.reason.as_str()),
            (Status::Done, 0, "")
        );
        assert!(entry.delivery.is_none());
        assert_eq!(entry.completed, Some(completion));
        assert!(system.copies.borrow().contains(&("/a".to_string(), A.to_string())));
        assert_eq!(system.notices.borrow().len(), 1);
    }

    #[test]
    fn an_interrupted_copy_resumes_without_stage_calls_and_keeps_its_pinned_root() {
        for generate in [true, false] {
            let system = Fake::new(&[(A, meeting("GoogleMeet"))]);
            system.add_destination("archive", "/a");
            system.add_destination("archive", "/b");
            let route = Route {
                destination: "archive".into(),
                path: RelativePath::new("minutes.html").unwrap(),
            };
            system.add_report_at("/a", "minutes.html");
            let entry = Entry {
                status: Status::Done,
                placed: Some(route.clone()),
                completed: Some(Completion {
                    destination: "archive".into(),
                    root: Some("/a".into()),
                    path: route.path.clone(),
                    at: Some("2026-11-26T10:05:00".into()),
                }),
                delivery: Some(Delivery {
                    artifact: artifact(),
                    route: Some(route),
                    placement: Some(Placement {
                        root: "/a".into(),
                        make_parents: false,
                        copy: Some(RecordingCopy {
                            path: RelativePath::new(A).unwrap(),
                            placed: false,
                        }),
                    }),
                }),
                ..Entry::new(Status::Done, 1, 1.0, meeting("GoogleMeet"))
            };
            let completion = entry.completed.clone();
            system.state.borrow_mut().insert(A.into(), entry);
            if generate {
                system.run();
            } else {
                system.run_with_rules(rules_with_generate(false));
            }
            assert_eq!(system.calls(), [], "generate={generate}");
            assert!(system.copies.borrow().contains(&("/a".to_string(), A.to_string())));
            assert!(!system.copies.borrow().contains(&("/b".to_string(), A.to_string())));
            let entry = system.entry(A);
            assert_eq!(entry.completed, completion);
            assert!(entry.delivery.is_none());
            assert!(system.notices.borrow().is_empty());
        }
    }

    #[test]
    fn copy_recording_at_the_default_place_is_already_the_original() {
        let system = Fake::new(&[(A, meeting("GoogleMeet"))]);
        system.copy_recording.set(true);
        system.run();
        assert_eq!(system.calls(), calls(&[(1, A), (2, A)]));
        assert!(system.reports_at("/r", &decide::report_name(A)));
        assert!(system.copies.borrow().is_empty());
        let entry = system.entry(A);
        assert!(entry.completed.is_some());
        assert!(entry.delivery.is_none());
    }

    fn place(source: FilesSource, destination: &str, root: &str, path: &str) -> PlannedFilesAction {
        PlannedFilesAction::Place(PlannedPlace {
            source,
            destination: destination.into(),
            root: root.into(),
            path: RelativePath::new(path).unwrap(),
        })
    }

    fn delete(sha256: &str) -> PlannedFilesAction {
        PlannedFilesAction::Delete { sha256: sha256.into() }
    }

    fn files_done(
        system: &Fake,
        name: &str,
        allow_delete_recording: bool,
        actions: Vec<PlannedFilesAction>,
        uploaded_urls: &[&str],
    ) -> FilesScript {
        FilesScript::Done(AcceptedFiles {
            plan: FilesPlan {
                sha256: system.digest_of(name),
                allow_delete_recording,
                actions,
            },
            uploaded_urls: uploaded_urls.iter().map(|url| url.to_string()).collect(),
        })
    }

    fn archive_system() -> Fake {
        let system = Fake::new(&[(A, meeting("GoogleMeet"))]);
        system.add_destination("archive", "/a");
        system.route(
            A,
            Route {
                destination: "archive".into(),
                path: RelativePath::new("minutes.html").unwrap(),
            },
        );
        system
    }

    #[test]
    fn files_waits_for_saved_completion_and_planned_recording_copy() {
        let system = archive_system();
        system.copy_recording.set(true);
        system.copy_fails.set(true);
        system.enable_files(false);
        system.run();
        assert!(system.files_calls().is_empty(), "files ran before the copy");
        let pending = system.entry(A);
        assert!(pending.completed.is_some());
        assert!(matches!(pending.files.as_ref().unwrap().phase, FilesPhase::Script));
        assert!(
            !pending
                .delivery
                .as_ref()
                .unwrap()
                .placement
                .as_ref()
                .unwrap()
                .copy
                .as_ref()
                .unwrap()
                .placed
        );

        system.copy_fails.set(false);
        system.run();
        assert_eq!(system.files_calls(), [A.to_string()]);
        assert!(system.reports_at("/a", "minutes.html"));
        assert!(system.copies.borrow().contains(&("/a".to_string(), A.to_string())));
        assert_eq!(system.destinations_chosen.get(), 1);
        let entry = system.entry(A);
        assert_eq!(entry.status, Status::Done);
        assert!(entry.delivery.is_none());
        assert!(matches!(
            entry.files.as_ref().unwrap().phase,
            FilesPhase::Finished { error: None }
        ));
        assert_eq!(*system.notices.borrow(), [format!("Minutes ready: {A} → minutes.html")]);
        assert_eq!(system.calls(), calls(&[(1, A), (2, A)]));
    }

    #[test]
    fn files_work_waits_while_a_recording_is_being_made() {
        let system = archive_system();
        system.enable_files(false);
        system.files_script(
            A,
            vec![FilesScript::Failed {
                reason: "upload service busy".into(),
                will_repeat: false,
            }],
        );
        system.run();
        assert_eq!(system.files_calls(), [A.to_string()]);
        assert_eq!(system.entry(A).files.as_ref().unwrap().attempts, 1);

        system.recording_now.set(true);
        system.run();
        assert_eq!(system.files_calls(), [A.to_string()], "files ran while recording");
        let waiting = system.entry(A);
        assert_eq!(waiting.files.as_ref().unwrap().attempts, 1);
        assert!(matches!(waiting.files.as_ref().unwrap().phase, FilesPhase::Script));

        system.recording_now.set(false);
        system.run();
        assert_eq!(system.files_calls(), [A.to_string(), A.to_string()]);
        assert!(matches!(
            system.entry(A).files.as_ref().unwrap().phase,
            FilesPhase::Finished { error: None }
        ));
    }

    #[test]
    fn a_report_placed_during_a_recording_leaves_its_files_stage_for_later() {
        let system = archive_system();
        system.enable_files(false);
        system.recording_from_call.set(Some(1));
        system.run();
        assert_eq!(system.calls(), calls(&[(1, A), (2, A)]));
        assert!(system.reports_at("/a", "minutes.html"));
        assert!(system.files_calls().is_empty(), "files ran while recording");
        let entry = system.entry(A);
        assert!(entry.delivery.is_some(), "the delivery is kept for the files stage");
        assert!(matches!(entry.files.as_ref().unwrap().phase, FilesPhase::Script));
        assert_eq!(entry.files.as_ref().unwrap().attempts, 0);

        system.recording_from_call.set(None);
        system.run();
        assert_eq!(system.files_calls(), [A.to_string()]);
        let entry = system.entry(A);
        assert!(entry.delivery.is_none());
        assert!(matches!(
            entry.files.as_ref().unwrap().phase,
            FilesPhase::Finished { error: None }
        ));
        assert_eq!(system.calls(), calls(&[(1, A), (2, A)]), "nothing was generated again");
    }

    #[test]
    fn a_files_script_stopped_by_a_recording_gets_its_attempt_back() {
        let system = archive_system();
        system.enable_files(false);
        system.files_script(A, vec![FilesScript::Stopped]);
        system.run();
        assert_eq!(system.files_calls(), [A.to_string()]);
        let stopped = system.entry(A);
        assert_eq!(stopped.files.as_ref().unwrap().attempts, 0);
        assert!(matches!(stopped.files.as_ref().unwrap().phase, FilesPhase::Script));

        system.run();
        assert_eq!(system.files_calls(), [A.to_string(), A.to_string()]);
        let entry = system.entry(A);
        assert_eq!(entry.files.as_ref().unwrap().attempts, 1);
        assert!(matches!(
            entry.files.as_ref().unwrap().phase,
            FilesPhase::Finished { error: None }
        ));
    }

    #[test]
    fn files_retry_resumes_accepted_actions_without_generation_or_republication() {
        let system = archive_system();
        system.enable_files(false);
        system.place_fails.set(false);
        system.files_place_fails.set(true);
        system.files_script(
            A,
            vec![files_done(
                &system,
                A,
                false,
                vec![place(FilesSource::Report, "archive", "/a", "report-copy.html")],
                &[],
            )],
        );
        system.run();
        assert_eq!(system.calls(), calls(&[(1, A), (2, A)]));
        assert_eq!(system.files_calls(), [A.to_string()]);
        let pending = system.entry(A);
        assert_eq!(pending.status, Status::Done);
        assert_eq!(
            pending.delivery.as_ref().unwrap().route.as_ref().unwrap().path.as_str(),
            "minutes.html"
        );
        assert!(matches!(
            pending.files.as_ref().unwrap().phase,
            FilesPhase::Apply { next: 0, .. }
        ));
        assert!(
            !system
                .placed_files
                .borrow()
                .contains_key(&("/a".to_string(), "report-copy.html".to_string()))
        );

        system.files_place_fails.set(false);
        system.run();
        assert_eq!(system.calls(), calls(&[(1, A), (2, A)]));
        assert_eq!(system.destinations_chosen.get(), 1);
        assert_eq!(system.files_calls(), [A.to_string()]);
        assert!(
            system
                .placed_files
                .borrow()
                .contains_key(&("/a".to_string(), "report-copy.html".to_string()))
        );
        assert!(system.reports_at("/a", "minutes.html"));
        let entry = system.entry(A);
        assert!(entry.delivery.is_none());
        assert!(matches!(
            entry.files.as_ref().unwrap().phase,
            FilesPhase::Finished { error: None }
        ));
        assert_eq!(entry.files.as_ref().unwrap().attempts, 2);
    }

    #[test]
    fn files_reconciles_a_placement_after_its_cursor_save_is_interrupted() {
        let system = archive_system();
        system.enable_files(false);
        system.files_script(
            A,
            vec![files_done(
                &system,
                A,
                false,
                vec![place(FilesSource::Report, "archive", "/a", "report-copy.html")],
                &[],
            )],
        );
        system.fail_save_when(|entries| {
            entries.get(A).is_some_and(|entry| {
                matches!(
                    entry.files.as_ref().map(|work| &work.phase),
                    Some(FilesPhase::Apply { next: 1, .. })
                )
            })
        });
        assert!(Runner::new(&system, rules(), None).run().is_err());
        assert!(
            system
                .placed_files
                .borrow()
                .contains_key(&("/a".to_string(), "report-copy.html".to_string()))
        );
        let saved = system.entry(A);
        assert!(matches!(
            saved.files.as_ref().unwrap().phase,
            FilesPhase::Apply { next: 0, .. }
        ));

        system.stop_failing_save();
        system.run();
        assert_eq!(system.files_calls(), [A.to_string()]);
        assert_eq!(system.calls(), calls(&[(1, A), (2, A)]));
        assert!(system.reports_at("/a", "minutes.html"));
        assert!(
            system
                .placed_files
                .borrow()
                .contains_key(&("/a".to_string(), "report-copy.html".to_string()))
        );
        assert!(system.files_receipts.borrow().is_empty());
        let entry = system.entry(A);
        assert!(entry.delivery.is_none());
        assert!(matches!(
            entry.files.as_ref().unwrap().phase,
            FilesPhase::Finished { error: None }
        ));
    }

    #[test]
    fn files_attempts_stop_at_the_limit_and_minutes_remain_done() {
        let system = archive_system();
        system.enable_files(false);
        system.files_script(
            A,
            std::iter::once(FilesScript::Error("files script timed out".into()))
                .chain((0..4).map(|_| FilesScript::Failed {
                    reason: "temporary files error".into(),
                    will_repeat: false,
                }))
                .collect(),
        );
        system.run();
        system.run();
        assert!(matches!(
            system.entry(A).files.as_ref().unwrap().phase,
            FilesPhase::Script
        ));
        system.run();
        let entry = system.entry(A);
        assert_eq!(entry.status, Status::Done);
        assert_eq!(entry.files.as_ref().unwrap().attempts, 3);
        let FilesPhase::Finished { error } = &entry.files.as_ref().unwrap().phase else {
            panic!("files stage did not finish");
        };
        assert!(
            error
                .as_deref()
                .is_some_and(|error| error.contains("temporary files error"))
        );
        assert!(entry.delivery.is_none());
        assert!(system.reports_at("/a", "minutes.html"));
        assert_eq!(system.files_calls(), [A.to_string(), A.to_string(), A.to_string()]);
        assert_eq!(system.calls(), calls(&[(1, A), (2, A)]));
        assert!(
            system
                .notices
                .borrow()
                .iter()
                .any(|notice| notice.starts_with("Files stage gave up"))
        );
        let notices = system.notices.borrow().len();
        system.run();
        assert_eq!(system.notices.borrow().len(), notices);
        assert_eq!(system.files_calls().len(), 3);
        assert!(system.reports_at("/a", "minutes.html"));
    }

    #[test]
    fn files_delete_refusal_preserves_the_recording_and_stage_success() {
        let system = archive_system();
        system.enable_files(false);
        system.files_script(
            A,
            vec![files_done(&system, A, false, vec![delete(&system.digest_of(A))], &[])],
        );
        system.run();
        let entry = system.entry(A);
        assert_eq!(entry.status, Status::Done);
        assert!(entry.delivery.is_none());
        assert!(matches!(
            entry.files.as_ref().unwrap().phase,
            FilesPhase::Finished { error: None }
        ));
        assert!(system.files.contains_key(A));
        assert!(!system.trashed.borrow().contains(&A.to_string()));
        assert_eq!(system.digest_of(A), crate::setup::sha256_hex(A.as_bytes()));
        assert!(!system.trash_attempts.borrow().is_empty());
        assert!(
            !system
                .notices
                .borrow()
                .iter()
                .any(|notice| notice.starts_with("Recording moved to the trash"))
        );

        let wrong_digest = Fake::new(&[(A, meeting("GoogleMeet"))]);
        wrong_digest.add_destination("archive", "/a");
        wrong_digest.route(
            A,
            Route {
                destination: "archive".into(),
                path: RelativePath::new("minutes.html").unwrap(),
            },
        );
        wrong_digest.enable_files(true);
        wrong_digest.files_script(
            A,
            vec![files_done(&wrong_digest, A, true, vec![delete(&"0".repeat(64))], &[])],
        );
        wrong_digest.run();
        assert!(!wrong_digest.trashed.borrow().contains(&A.to_string()));
        assert!(wrong_digest.files.contains_key(A));
        assert!(matches!(
            wrong_digest.entry(A).files.as_ref().unwrap().phase,
            FilesPhase::Finished { error: None }
        ));
    }

    #[test]
    fn files_moves_only_the_matching_original_after_other_actions() {
        let system = archive_system();
        system.enable_files(true);
        system.files_script(
            A,
            vec![files_done(
                &system,
                A,
                true,
                vec![
                    place(FilesSource::Report, "archive", "/a", "kept.html"),
                    delete(&system.digest_of(A)),
                ],
                &["https://example.invalid/after"],
            )],
        );
        system.files_place_fails.set(true);
        system.run();
        assert!(
            system.trash_attempts.borrow().is_empty(),
            "a delete ran before a failed place"
        );
        assert!(!system.trashed.borrow().contains(&A.to_string()));
        assert!(matches!(
            system.entry(A).files.as_ref().unwrap().phase,
            FilesPhase::Apply { next: 0, .. }
        ));

        system.files_place_fails.set(false);
        system.run();
        let entry = system.entry(A);
        assert_eq!(entry.status, Status::Done);
        assert!(entry.delivery.is_none());
        assert!(matches!(
            entry.files.as_ref().unwrap().phase,
            FilesPhase::Finished { error: None }
        ));
        assert_eq!(
            entry.files.as_ref().unwrap().uploaded_urls,
            ["https://example.invalid/after"]
        );
        assert!(
            system
                .placed_files
                .borrow()
                .contains_key(&("/a".to_string(), "kept.html".to_string()))
        );
        assert_eq!(*system.trashed.borrow(), [A.to_string()]);
        assert!(!system.recordings().unwrap().contains(&A.to_string()));
        assert!(system.reports_at("/a", "minutes.html"));
        assert!(
            system
                .notices
                .borrow()
                .iter()
                .any(|notice| notice.starts_with("Recording moved to the trash"))
        );
        assert_eq!(system.files_calls(), [A.to_string()]);
    }

    #[test]
    fn files_recovers_after_trash_with_no_recording_and_refuses_a_replacement() {
        let system = archive_system();
        system.enable_files(true);
        system.files_script(
            A,
            vec![files_done(&system, A, true, vec![delete(&system.digest_of(A))], &[])],
        );
        system.fail_save_when(|entries| {
            entries.get(A).is_some_and(|entry| {
                matches!(
                    entry.files.as_ref().map(|work| &work.phase),
                    Some(FilesPhase::Apply { next: 1, .. })
                )
            })
        });
        assert!(Runner::new(&system, rules(), None).run().is_err());
        assert!(system.trashed.borrow().contains(&A.to_string()));
        assert!(system.entry(A).completed.is_some());

        system.stop_failing_save();
        system.run();
        assert_eq!(system.files_calls(), [A.to_string()]);
        assert_eq!(*system.trashed.borrow(), [A.to_string()]);
        let entry = system.entry(A);
        assert_eq!(entry.status, Status::Done);
        assert!(entry.delivery.is_none());
        assert!(matches!(
            entry.files.as_ref().unwrap().phase,
            FilesPhase::Finished { error: None }
        ));
        assert!(system.reports_at("/a", "minutes.html"));

        let replaced = archive_system();
        replaced.enable_files(true);
        replaced.files_script(
            A,
            vec![files_done(
                &replaced,
                A,
                true,
                vec![delete(&replaced.digest_of(A))],
                &[],
            )],
        );
        replaced.fail_save_when(|entries| {
            entries.get(A).is_some_and(|entry| {
                matches!(
                    entry.files.as_ref().map(|work| &work.phase),
                    Some(FilesPhase::Apply { next: 1, .. })
                )
            })
        });
        assert!(Runner::new(&replaced, rules(), None).run().is_err());
        replaced.stop_failing_save();
        replaced.trashed.borrow_mut().clear();
        replaced.set_digest(A, &crate::setup::sha256_hex(b"replacement bytes"));
        replaced.run();
        assert!(!replaced.trashed.borrow().contains(&A.to_string()));
        assert!(replaced.recordings().unwrap().contains(&A.to_string()));
        assert!(matches!(
            replaced.entry(A).files.as_ref().unwrap().phase,
            FilesPhase::Finished { error: None }
        ));
        assert_eq!(replaced.files_calls(), [A.to_string()]);
    }

    #[test]
    fn files_waiting_place_gives_the_attempt_back_and_waits() {
        let system = archive_system();
        system.add_destination("offline", "/offline");
        system.available_roots.borrow_mut().remove("/offline");
        system.enable_files(false);
        system.files_script(
            A,
            vec![files_done(
                &system,
                A,
                false,
                vec![place(FilesSource::Report, "offline", "/offline", "kept.html")],
                &[],
            )],
        );
        system.run();
        let pending = system.entry(A);
        assert_eq!(pending.status, Status::Done);
        assert!(pending.completed.is_some());
        assert!(pending.delivery.is_some());
        let work = pending.files.as_ref().unwrap();
        assert_eq!(work.attempts, 0);
        assert!(matches!(work.phase, FilesPhase::Apply { next: 0, .. }));
        assert!(
            !system
                .notices
                .borrow()
                .iter()
                .any(|notice| notice.starts_with("Files stage gave up"))
        );

        system.run();
        assert_eq!(system.entry(A).files.as_ref().unwrap().attempts, 0);
        assert_eq!(system.files_calls(), [A.to_string()]);

        system.available_roots.borrow_mut().insert("/offline".into());
        system.run();
        let entry = system.entry(A);
        assert!(entry.delivery.is_none());
        assert_eq!(entry.files.as_ref().unwrap().attempts, 1);
        assert!(matches!(
            entry.files.as_ref().unwrap().phase,
            FilesPhase::Finished { error: None }
        ));
        assert!(
            system
                .placed_files
                .borrow()
                .contains_key(&("/offline".to_string(), "kept.html".to_string()))
        );
        assert_eq!(system.files_calls(), [A.to_string()]);
    }

    #[test]
    fn files_work_without_its_delivery_finishes_without_charging_or_holding() {
        let system = archive_system();
        system.enable_files(false);
        system.files_script(
            A,
            vec![files_done(
                &system,
                A,
                false,
                vec![place(FilesSource::Report, "archive", "/a", "kept.html")],
                &[],
            )],
        );
        system.files_place_fails.set(true);
        system.run();
        let before = system.entry(A);
        assert_eq!(before.status, Status::Done);
        assert_eq!(before.attempts, 0);
        let completed = before.completed.clone();
        assert!(before.delivery.is_some());
        assert!(matches!(
            before.files.as_ref().unwrap().phase,
            FilesPhase::Apply { next: 0, .. }
        ));
        system.state.borrow_mut().get_mut(A).unwrap().delivery = None;
        system.files_place_fails.set(false);
        system.run();
        let entry = system.entry(A);
        assert_eq!(entry.status, Status::Done);
        assert_eq!(entry.attempts, 0);
        assert_eq!(entry.completed, completed);
        assert_eq!(entry.running, None);
        let FilesPhase::Finished { error: Some(error) } = &entry.files.as_ref().unwrap().phase else {
            panic!(
                "pending files work without a delivery did not finish: {:?}",
                entry.files
            );
        };
        assert!(error.contains("delivery"), "{error}");
        assert!(entry.delivery.is_none());
        assert_eq!(system.files_calls(), [A.to_string()]);
        system.run();
        assert_eq!(system.entry(A).files, entry.files);
    }

    #[test]
    fn files_resumes_when_generation_is_off_and_does_not_rerun_after_redo() {
        let system = archive_system();
        system.enable_files(false);
        system.files_script(
            A,
            vec![files_done(
                &system,
                A,
                false,
                vec![place(FilesSource::Report, "archive", "/a", "kept.html")],
                &[],
            )],
        );
        system.files_place_fails.set(true);
        system.run();
        assert!(matches!(
            system.entry(A).files.as_ref().unwrap().phase,
            FilesPhase::Apply { next: 0, .. }
        ));
        system.files_place_fails.set(false);
        system.trashed.borrow_mut().push(A.into());
        system.run_with_rules(rules_with_generate(false));
        assert_eq!(system.calls(), calls(&[(1, A), (2, A)]));
        assert_eq!(system.destinations_chosen.get(), 1);
        assert_eq!(system.files_calls(), [A.to_string()]);
        assert!(
            system
                .placed_files
                .borrow()
                .contains_key(&("/a".to_string(), "kept.html".to_string()))
        );
        let entry = system.entry(A);
        assert_eq!(entry.status, Status::Done);
        assert!(entry.delivery.is_none());
        assert!(matches!(
            entry.files.as_ref().unwrap().phase,
            FilesPhase::Finished { error: None }
        ));

        system.trashed.borrow_mut().clear();
        system.cached.borrow_mut().insert(A.into());
        system.remove_report_at("/a", "minutes.html");
        Runner::new(
            &system,
            rules(),
            Some(NamedRun {
                name: A.into(),
                redo: true,
            }),
        )
        .run()
        .unwrap();
        assert_eq!(system.calls(), calls(&[(1, A), (2, A), (2, A)]));
        assert_eq!(system.files_calls(), [A.to_string()]);
        assert!(system.reports_at("/a", "minutes.html"));
        assert!(matches!(
            system.entry(A).files.as_ref().unwrap().phase,
            FilesPhase::Finished { error: None }
        ));

        let recreated = Fake::new(&[(A, meeting("GoogleMeet"))]);
        recreated.enable_files(false);
        recreated.cached.borrow_mut().insert(A.into());
        recreated.run();
        assert_eq!(recreated.files_calls(), [A.to_string()]);
        assert!(recreated.reports_at("/r", &decide::report_name(A)));
        recreated.remove_report_at("/r", &decide::report_name(A));
        recreated.run();
        assert_eq!(recreated.calls(), calls(&[(1, A), (2, A), (2, A)]));
        assert_eq!(recreated.files_calls(), [A.to_string()]);
        assert!(recreated.reports_at("/r", &decide::report_name(A)));
        assert!(matches!(
            recreated.entry(A).files.as_ref().unwrap().phase,
            FilesPhase::Finished { error: None }
        ));
    }
}
