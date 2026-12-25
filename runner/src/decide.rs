//! Pure decisions: which recordings qualify, whether a recording is being made, what to run next.
//!
//! Nothing here touches the file system, the clock or a process. The rules are in
//! docs/adr/adr-20261129-derive-the-queue-from-the-recordings-folder.md.

use serde::{Deserialize, Serialize};

use crate::time::{LocalTime, three_numbers};

/// The stages a recording goes through.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Deserialize, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Stage {
    /// Stage 1: transcription and frames, on the local GPU.
    Transcribe,
    /// Stage 2: claude writes the minutes.
    #[serde(rename = "generate")]
    Minutes,
    Destination,
    /// Stage 4: the optional file operations script after the report is placed.
    Files,
}

impl Stage {
    /// The number the state file and the log use.
    pub fn number(self) -> u8 {
        match self {
            Stage::Transcribe => 1,
            Stage::Minutes => 2,
            Stage::Destination => 3,
            Stage::Files => 4,
        }
    }
}

/// The local start time in a recording's file name, or None when the name is not a recording's.
///
/// meeting-assistant names a recording `<date>_<time>_<label>.mp4`, with `_<n>` when the name was taken.
/// The label is what the recorder's `sanitize_label` leaves: nonempty, with no control characters,
/// whitespace or `<>:"/\|?*`. The recorder's intermediate `<stem>.merging.mp4` is excluded; a genuine
/// label ending in `.merging` has the same name and is skipped too.
pub fn recording_start(name: &str) -> Option<LocalTime> {
    if name.ends_with(".merging.mp4") {
        return None;
    }
    let stem = name.strip_suffix(".mp4")?;
    let mut parts = stem.splitn(3, '_');
    let (date, time, label) = (parts.next()?, parts.next()?, parts.next()?);
    let [year, month, day] = three_numbers(date, '-', [4, 2, 2])?;
    let [hour, minute, second] = three_numbers(time, '-', [2, 2, 2])?;
    if !valid_label(label) {
        return None;
    }
    LocalTime::new(i32::try_from(year).ok()?, month, day, hour, minute, second)
}

fn valid_label(label: &str) -> bool {
    !label.is_empty()
        && !label
            .chars()
            .any(|c| c.is_control() || c.is_whitespace() || "<>:\"/\\|?*".contains(c))
}

/// The report written next to a recording: the same name with `.html`.
pub fn report_name(recording: &str) -> String {
    format!("{}.html", recording.strip_suffix(".mp4").unwrap_or(recording))
}

/// What the runner needs to know about a recording, read from its file.
#[derive(Debug, Clone, PartialEq)]
pub struct Probe {
    pub app: Option<String>,
    pub audio_tracks: usize,
    pub duration_sec: f64,
}

/// Why a recording does not qualify, or None when it does.
pub fn disqualification(probe: &Probe, apps: &[String], min_seconds: f64) -> Option<String> {
    let app = probe.app.as_deref().filter(|app| !app.is_empty());
    if !app.is_some_and(|app| apps.iter().any(|known| known == app)) {
        return Some(format!(
            "app {} is not one of {}",
            app.unwrap_or("unknown"),
            apps.join(", ")
        ));
    }
    if let Some(reason) = missing_track(probe) {
        return Some(reason);
    }
    if probe.duration_sec < min_seconds {
        return Some(format!(
            "{:.1} min is shorter than {:.0} min",
            probe.duration_sec / 60.0,
            min_seconds / 60.0
        ));
    }
    None
}

/// Why a recording that the user named cannot be processed. The app and the length are the user's call then;
/// stage 1 still needs the two audio tracks.
pub fn disqualification_when_named(probe: &Probe) -> Option<String> {
    missing_track(probe)
}

fn missing_track(probe: &Probe) -> Option<String> {
    (probe.audio_tracks < 2).then(|| format!("{} audio track(s), two are needed", probe.audio_tracks))
}

/// A recording is being made while a file in the in-progress folder was written within the threshold.
///
/// Files left there after a failed start or a failed move stay unchanged, so they do not count.
pub fn recording_in_progress(mtimes: &[f64], now: f64, threshold_sec: f64) -> bool {
    mtimes.iter().any(|mtime| now - mtime < threshold_sec)
}

/// A recording that waits for a stage.
#[derive(Debug, Clone, PartialEq)]
pub struct Waiting {
    pub name: String,
    pub start: LocalTime,
    pub stage: Stage,
}

/// What a runner does next.
#[derive(Debug, Clone, PartialEq)]
pub enum Next {
    Run { stage: Stage, name: String },
    Finish(String),
}

/// Stage 1 on the oldest recording while nothing is recorded, else stage 2 on the oldest, else finish.
///
/// Stage 1 goes first because it can run only while nothing is recorded; stage 2 can run at any time.
pub fn next_step(waiting: &[Waiting], recording: bool) -> Next {
    let oldest = |stage: Stage| {
        waiting
            .iter()
            .filter(|w| w.stage == stage)
            .min_by(|a, b| (a.start, &a.name).cmp(&(b.start, &b.name)))
    };
    let transcribe = oldest(Stage::Transcribe);
    if let Some(w) = transcribe
        && !recording
    {
        return Next::Run {
            stage: Stage::Transcribe,
            name: w.name.clone(),
        };
    }
    if let Some(w) = waiting
        .iter()
        .filter(|w| w.stage != Stage::Transcribe)
        .min_by_key(|w| (w.start, &w.name))
    {
        return Next::Run {
            stage: w.stage,
            name: w.name.clone(),
        };
    }
    if transcribe.is_some() {
        return Next::Finish("a recording is being made; transcription waits".into());
    }
    Next::Finish("nothing waits".into())
}

#[cfg(test)]
mod tests {
    use super::*;

    const A: &str = "2026-11-26_10-00-00_GoogleMeet.mp4";
    const B: &str = "2026-11-26_11-00-00_GoogleMeet.mp4";
    const C: &str = "2026-11-26_12-00-00_ZoomWeb.mp4";

    fn apps() -> Vec<String> {
        vec!["GoogleMeet".into(), "ZoomWeb".into()]
    }

    fn waiting(name: &str, stage: Stage) -> Waiting {
        Waiting {
            name: name.into(),
            start: recording_start(name).unwrap(),
            stage,
        }
    }

    fn probe(app: Option<&str>, audio_tracks: usize, duration_sec: f64) -> Probe {
        Probe {
            app: app.map(String::from),
            audio_tracks,
            duration_sec,
        }
    }

    #[test]
    fn a_recording_name_gives_its_start() {
        assert_eq!(
            recording_start("2026-11-26_12-34-56_GoogleMeet.mp4"),
            LocalTime::new(2026, 11, 26, 12, 34, 56)
        );
        assert_eq!(
            recording_start("2026-11-17_10-00-00_Zoom_2.mp4"),
            LocalTime::new(2026, 11, 17, 10, 0, 0)
        );
    }

    #[test]
    fn every_name_the_recorder_can_give_is_taken() {
        let labels = [
            "Zoom",
            "Web--Meet-Zoom",
            "a-b-c-d-e-f-g-h-i",
            "réunion",
            "Meeting",
            "会議",
            "Zoom-2",
            "Zoom_2",
            "Zoom_2_3",
            "Web.Meet_a-b",
            "日本語-会議",
            "Team-(weekly),x",
            "a[b]{c},d",
        ];
        for label in labels {
            for suffix in ["", "_2", "_10"] {
                let name = format!("2026-11-26_12-34-56_{label}{suffix}.mp4");
                assert_eq!(
                    recording_start(&name),
                    LocalTime::new(2026, 11, 26, 12, 34, 56),
                    "{name}"
                );
            }
        }
    }

    #[test]
    fn other_files_are_not_recordings() {
        for name in [
            "selftest.mp4",
            "2026-11-26_12-34-56_GoogleMeet.webm",
            "2026-11-26_12-34-56_GoogleMeet.MP4",
            "2026-11-26_GoogleMeet.mp4",
            "2026-11-26_12-34-56_GoogleMeet.merging.mp4",
            "2026-11-26_12-34-56_会議.merging.mp4",
            "2026-11-26_12-34-56_GoogleMeet_2.merging.mp4",
            ".2026-11-26_12-34-56_X.mp4",
            "2026-11-26_12-34-56_.mp4",
            "2026-11-26_12-34-56_Zoom 2.mp4",
            "2026-11-26_12-34-56_Zoom\t2.mp4",
            "2026-11-26_12-34-56_Zoom:2.mp4",
            "2026-11-26_12-34-56_Zoom/2.mp4",
            "2026-11-26_12-34-56_Zoom\\2.mp4",
            "2026-11-26_12-34-56_Zoom*2.mp4",
            "2026-02-30_12-01-26_GoogleMeet.mp4",
        ] {
            assert_eq!(recording_start(name), None, "{name}");
        }
    }

    #[test]
    fn the_report_has_the_recordings_name_with_html() {
        assert_eq!(
            report_name("2026-11-26_12-34-56_GoogleMeet.mp4"),
            "2026-11-26_12-34-56_GoogleMeet.html"
        );
    }

    #[test]
    fn a_long_meeting_of_a_known_app_with_two_tracks_qualifies() {
        assert_eq!(
            disqualification(&probe(Some("GoogleMeet"), 2, 1800.0), &apps(), 300.0),
            None
        );
    }

    #[test]
    fn manual_recordings_short_meetings_and_single_tracks_do_not() {
        let why = |p: Probe| disqualification(&p, &apps(), 300.0).unwrap();
        assert!(why(probe(Some("Manual"), 2, 1800.0)).contains("Manual"));
        assert!(why(probe(None, 2, 1800.0)).contains("unknown"));
        assert!(why(probe(Some(""), 2, 1800.0)).contains("unknown"));
        assert!(why(probe(Some("ZoomWeb"), 1, 1800.0)).contains("audio track"));
        assert_eq!(why(probe(Some("ZoomWeb"), 2, 299.0)), "5.0 min is shorter than 5 min");
    }

    #[test]
    fn a_named_recording_needs_only_two_tracks() {
        assert_eq!(disqualification_when_named(&probe(Some("Slack"), 2, 60.0)), None);
        assert_eq!(disqualification_when_named(&probe(None, 2, 60.0)), None);
        assert!(
            disqualification_when_named(&probe(Some("GoogleMeet"), 1, 1800.0))
                .unwrap()
                .contains("audio track")
        );
    }

    #[test]
    fn a_file_written_within_the_threshold_means_a_recording() {
        assert!(recording_in_progress(&[1000.0, 50.0], 1030.0, 60.0));
    }

    #[test]
    fn files_left_unchanged_do_not() {
        assert!(!recording_in_progress(&[100.0], 1030.0, 60.0));
        assert!(!recording_in_progress(&[], 1030.0, 60.0));
    }

    #[test]
    fn transcription_goes_first_oldest_first() {
        let items = [
            waiting(C, Stage::Transcribe),
            waiting(A, Stage::Minutes),
            waiting(B, Stage::Transcribe),
        ];
        assert_eq!(
            next_step(&items, false),
            Next::Run {
                stage: Stage::Transcribe,
                name: B.into()
            }
        );
    }

    #[test]
    fn while_recording_only_minutes_proceed() {
        let items = [
            waiting(B, Stage::Transcribe),
            waiting(C, Stage::Minutes),
            waiting(A, Stage::Minutes),
        ];
        assert_eq!(
            next_step(&items, true),
            Next::Run {
                stage: Stage::Minutes,
                name: A.into()
            }
        );
    }

    #[test]
    fn it_finishes_when_nothing_can_run() {
        assert!(matches!(
            next_step(&[waiting(B, Stage::Transcribe)], true),
            Next::Finish(_)
        ));
        assert_eq!(next_step(&[], false), Next::Finish("nothing waits".into()));
    }
}
