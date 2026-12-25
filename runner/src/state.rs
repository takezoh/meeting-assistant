//! Per-recording state: what each recording waits for, its attempts and the stage that is running.
//!
//! Adjacent HTML marks the default output as done. Other destinations have a completion record. Transitions are pure
//! functions on [`Entry`]. The state file is `{"recordings": {<file name>: Entry}}`, as the Python runner wrote it.

use std::collections::BTreeMap;

use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::decide::Stage;
use crate::error::Result;
use crate::files;
use crate::protocol::{FilesSource, RelativePath, Route, VerifiedArtifact};

/// What an entry waits for, or why it waits for nothing.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Status {
    /// Waits for stage 1.
    Transcribe,
    /// Waits for generation, or is done when its adjacent report exists.
    Minutes,
    Destination,
    Done,
    /// Failed too often; a person has to look.
    Held,
    /// Does not qualify.
    Skipped,
}

impl Status {
    pub fn as_str(self) -> &'static str {
        match self {
            Status::Transcribe => "transcribe",
            Status::Minutes => "minutes",
            Status::Destination => "destination",
            Status::Done => "done",
            Status::Held => "held",
            Status::Skipped => "skipped",
        }
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Entry {
    pub status: Status,
    #[serde(default)]
    pub size: u64,
    #[serde(default)]
    pub mtime: f64,
    #[serde(default)]
    pub attempts: u32,
    /// The number of the stage that a runner started and has not finished.
    #[serde(default)]
    pub running: Option<u8>,
    /// Why it is skipped or held, or the last failure.
    #[serde(default)]
    pub reason: String,
    /// probe.py's output.
    #[serde(default = "empty_object")]
    pub probe: Value,
    /// After publication, retained in Minutes or Done until the receipt and job residue have been removed.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub delivery: Option<Delivery>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub placed: Option<Route>,
    /// Where the finished minutes were placed, independent of later destination changes.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub completed: Option<Completion>,
    /// `Some(true)` for generation requested only by name, `Some(false)` for an automatic queue entry, and
    /// `None` for data written before this field existed.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub manual_minutes: Option<bool>,
    /// The optional files stage lifecycle for this recording. The marker stays after it finishes.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub files: Option<FilesWork>,
}

/// The files stage state for one recording.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct FilesWork {
    pub recordings_root: String,
    pub attempts: u32,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub uploaded_urls: Vec<String>,
    pub phase: FilesPhase,
}

/// What the files stage is doing now.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "phase", rename_all = "snake_case")]
pub enum FilesPhase {
    Script,
    Apply {
        plan: FilesPlan,
        next: usize,
    },
    Finished {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        error: Option<String>,
    },
}

/// The validated files actions saved before any of them is applied.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct FilesPlan {
    pub sha256: String,
    pub allow_delete_recording: bool,
    pub actions: Vec<PlannedFilesAction>,
}

/// One accepted files action. Places precede deletes in the plan.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "op", rename_all = "snake_case")]
pub enum PlannedFilesAction {
    Place(PlannedPlace),
    Delete { sha256: String },
}

/// One place action with its pinned destination root.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct PlannedPlace {
    pub source: FilesSource,
    pub destination: String,
    pub root: String,
    pub path: RelativePath,
}

/// A finished report's recorded location.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Completion {
    pub destination: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub root: Option<String>,
    pub path: RelativePath,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub at: Option<String>,
}

/// The physical destination root pinned before the first write of a placement.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Placement {
    pub root: String,
    /// Whether missing folders below the root may be made for a report in a subfolder.
    #[serde(default, skip_serializing_if = "is_false")]
    pub make_parents: bool,
    /// The recording copy published beside the report, when one was asked for.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub copy: Option<RecordingCopy>,
}

/// A recording copy planned beside the report, with whether its publication finished.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RecordingCopy {
    pub path: crate::protocol::RelativePath,
    #[serde(default)]
    pub placed: bool,
}

fn is_false(value: &bool) -> bool {
    !*value
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Delivery {
    pub artifact: VerifiedArtifact,
    pub route: Option<Route>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub placement: Option<Placement>,
}

fn empty_object() -> Value {
    Value::Object(Default::default())
}

impl Entry {
    pub fn new(status: Status, size: u64, mtime: f64, probe: Value) -> Entry {
        Entry {
            status,
            size,
            mtime,
            attempts: 0,
            running: None,
            reason: String::new(),
            probe,
            delivery: None,
            placed: None,
            completed: None,
            manual_minutes: None,
            files: None,
        }
    }

    pub(crate) fn published_delivery(&self) -> Option<&Delivery> {
        self.delivery
            .as_ref()
            .filter(|delivery| matches!(self.status, Status::Minutes | Status::Done) && delivery.route.is_some())
    }

    /// Whether generation for this entry requires naming the recording with `run-one`.
    ///
    /// A pre-upgrade entry that could have been transcribed with generation off is treated as named-only before
    /// the first run records that choice. Completed, placed and delivered entries take precedence.
    pub fn named_only(&self) -> bool {
        self.manual_minutes == Some(true)
            || (self.manual_minutes.is_none()
                && self.status == Status::Minutes
                && self.completed.is_none()
                && self.placed.is_none()
                && self.delivery.is_none()
                && self.running.is_none()
                && self.attempts == 0)
    }
}

/// Records the one-time named-only choice for untouched pre-upgrade `minutes` entries that pass `eligible`.
pub fn migrate_named_only(entries: &mut Entries, eligible: impl Fn(&str) -> bool) -> Vec<String> {
    let mut migrated = Vec::new();
    for (name, entry) in entries.iter_mut() {
        if entry.manual_minutes.is_none() && entry.named_only() && eligible(name) {
            entry.manual_minutes = Some(true);
            migrated.push(name.clone());
        }
    }
    migrated
}

pub type Entries = BTreeMap<String, Entry>;

pub fn started(entry: &Entry, stage: Stage) -> Entry {
    Entry {
        running: Some(stage.number()),
        ..entry.clone()
    }
}

pub fn succeeded(entry: &Entry, status: Status) -> Entry {
    Entry {
        status,
        running: None,
        attempts: 0,
        reason: String::new(),
        ..entry.clone()
    }
}

/// Stage 1 was stopped because a recording started; that is not the recording's fault.
pub fn stopped_for_recording(entry: &Entry) -> Entry {
    Entry {
        running: None,
        ..entry.clone()
    }
}

pub fn failed(entry: &Entry, reason: &str, max_attempts: u32) -> Entry {
    let attempts = entry.attempts + 1;
    let status = if attempts >= max_attempts {
        Status::Held
    } else {
        entry.status
    };
    Entry {
        status,
        running: None,
        attempts,
        reason: reason.to_string(),
        ..entry.clone()
    }
}

/// A stage marked as running when a runner takes the lock was interrupted: no other runner can hold it.
pub fn recovered(entry: &Entry, max_attempts: u32) -> Entry {
    match entry.running {
        Some(3)
            if entry.status == Status::Destination
                && entry.delivery.as_ref().is_some_and(|delivery| delivery.route.is_some()) =>
        {
            // The placement receipt can distinguish an interrupted publication from a conflicting file.
            Entry {
                running: None,
                ..entry.clone()
            }
        }
        Some(stage) => failed(entry, &format!("stage {stage} was interrupted"), max_attempts),
        None => entry.clone(),
    }
}

#[derive(Deserialize)]
struct StateFile {
    #[serde(default)]
    recordings: Entries,
}

#[derive(Serialize)]
struct StateFileRef<'a> {
    recordings: &'a Entries,
}

pub fn parse(text: &str) -> Result<Entries> {
    Ok(serde_json::from_str::<StateFile>(text)?.recordings)
}

pub fn render(entries: &Entries) -> String {
    files::to_json(&StateFileRef { recordings: entries }, 1)
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;

    #[test]
    fn transcription_leads_to_minutes() {
        let entry = Entry {
            attempts: 2,
            running: Some(1),
            reason: "x".into(),
            ..Entry::new(Status::Transcribe, 1, 1.0, json!({}))
        };
        let after = succeeded(&entry, Status::Minutes);
        assert_eq!(
            (after.status, after.attempts, after.running, after.reason.as_str()),
            (Status::Minutes, 0, None, "")
        );
    }

    #[test]
    fn an_entry_not_running_needs_no_recovery() {
        let entry = Entry::new(Status::Transcribe, 1, 1.0, json!({}));
        assert_eq!(recovered(&entry, 3), entry);
        assert_eq!(failed(&entry, "boom", 1).status, Status::Held);
        let interrupted = recovered(&started(&entry, Stage::Minutes), 3);
        assert_eq!((interrupted.attempts, interrupted.running), (1, None));
        assert_eq!(interrupted.reason, "stage 2 was interrupted");
    }

    #[test]
    fn the_state_file_round_trips_exactly() {
        let mut entries = Entries::new();
        let probe = json!({"x": "日本語", "duration_sec": 568.829709});
        entries.insert(
            "a.mp4".into(),
            Entry {
                attempts: 1,
                ..Entry::new(Status::Minutes, 3, 1795657158.9287095, probe)
            },
        );
        let text = render(&entries);
        assert!(text.contains("日本語"));
        assert!(text.contains("1795657158.9287095"));
        assert_eq!(parse(&text).unwrap(), entries);
    }

    #[test]
    fn entries_without_files_round_trip_unchanged_and_entries_with_files_round_trip() {
        let mut entries = Entries::new();
        let without = Entry::new(Status::Done, 3, 2.5, json!({"duration_sec": 1800.0}));
        entries.insert("old.mp4".into(), without.clone());
        let text = render(&entries);
        assert!(!text.contains("\"files\""), "{text}");
        assert_eq!(parse(&text).unwrap()["old.mp4"], without);

        let plan = FilesPlan {
            sha256: "a".repeat(64),
            allow_delete_recording: true,
            actions: vec![
                PlannedFilesAction::Place(PlannedPlace {
                    source: FilesSource::Transcript,
                    destination: "archive".into(),
                    root: "/archive".into(),
                    path: RelativePath::new("meeting/transcript.json").unwrap(),
                }),
                PlannedFilesAction::Delete { sha256: "b".repeat(64) },
            ],
        };
        let with = Entry {
            files: Some(FilesWork {
                recordings_root: "/recordings".into(),
                attempts: 2,
                uploaded_urls: vec!["https://example.invalid/upload".into()],
                phase: FilesPhase::Apply { plan, next: 1 },
            }),
            ..Entry::new(Status::Done, 3, 2.5, json!({}))
        };
        entries.insert("new.mp4".into(), with.clone());
        let text = render(&entries);
        assert!(text.contains("\"uploaded_urls\""), "{text}");
        assert!(text.contains("\"next\": 1"), "{text}");
        assert_eq!(parse(&text).unwrap()["new.mp4"], with);

        let finished = Entry {
            files: Some(FilesWork {
                recordings_root: "/recordings".into(),
                attempts: 1,
                uploaded_urls: Vec::new(),
                phase: FilesPhase::Finished {
                    error: Some("gave up".into()),
                },
            }),
            ..Entry::new(Status::Done, 3, 2.5, json!({}))
        };
        let text = serde_json::to_string(&finished).unwrap();
        assert!(!text.contains("uploaded_urls"), "{text}");
        assert_eq!(serde_json::from_str::<Entry>(&text).unwrap(), finished);
    }

    #[test]
    fn an_older_placement_record_is_read_and_new_placement_fields_round_trip() {
        let old = r#"{"root":"/a"}"#;
        let placement: Placement = serde_json::from_str(old).unwrap();
        assert_eq!(placement.root, "/a");
        assert!(!placement.make_parents);
        assert!(placement.copy.is_none());
        assert!(!serde_json::to_string(&placement).unwrap().contains("copy"));

        let placement = Placement {
            root: "/a".into(),
            make_parents: true,
            copy: Some(RecordingCopy {
                path: crate::protocol::RelativePath::new("sub/rec.mp4").unwrap(),
                placed: false,
            }),
        };
        let text = serde_json::to_string(&placement).unwrap();
        assert!(text.contains("\"make_parents\":true"), "{text}");
        assert!(text.contains("\"placed\":false"), "{text}");
        assert_eq!(serde_json::from_str::<Placement>(&text).unwrap(), placement);
    }

    #[test]
    fn the_python_runners_state_file_is_read() {
        let text = r#"{
 "recordings": {
  "2026-11-26_10-11-12_GoogleMeet.mp4": {
   "status": "minutes",
   "size": 188461391,
   "mtime": 1795657158.9287095,
   "attempts": 0,
   "running": null,
   "reason": "",
   "probe": {"meeting_assistant": {"app": "GoogleMeet"}}
  },
  "b.mp4": {"status": "held", "running": 2}
 }
}"#;
        let entries = parse(text).unwrap();
        let a = &entries["2026-11-26_10-11-12_GoogleMeet.mp4"];
        assert_eq!(
            (a.status, a.size, a.mtime),
            (Status::Minutes, 188461391, 1795657158.9287095)
        );
        assert_eq!(entries["b.mp4"].running, Some(2));
        assert_eq!(entries["b.mp4"].probe, json!({}));
        assert_eq!(parse("{}").unwrap(), Entries::new());
    }
}
