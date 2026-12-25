//! The JSON v1 boundary between the runner and each processing script.

use std::collections::{BTreeMap, BTreeSet};
use std::fmt;

use serde::{Deserialize, Serialize};
use serde_json::{Map, Value, json};

use crate::decide::Stage;
use crate::error::{Error, Result};
use crate::runner::Outcome;

pub const VERSION: u8 = 1;
pub const RECORDINGS: &str = "recordings";
pub const MAX_JSON: u64 = 32 * 1024 * 1024;
pub const MAX_ARTIFACT: u64 = 128 * 1024 * 1024;

#[derive(Debug, Clone, PartialEq, Eq, Deserialize, Serialize)]
#[serde(try_from = "String", into = "String")]
pub struct RelativePath(String);

impl RelativePath {
    pub fn new(value: impl Into<String>) -> Result<Self> {
        Self::try_from(value.into()).map_err(Error::new)
    }

    pub fn as_str(&self) -> &str {
        &self.0
    }

    pub fn filename(&self) -> &str {
        self.0.rsplit('/').next().unwrap_or(&self.0)
    }
}

impl TryFrom<String> for RelativePath {
    type Error = &'static str;

    fn try_from(value: String) -> std::result::Result<Self, Self::Error> {
        if value.len() > 4096
            || value.contains(['\\', ':'])
            || value.chars().any(char::is_control)
            || value
                .split('/')
                .any(|part| matches!(part, "" | "." | "..") || part.len() > 255)
        {
            return Err("expected a safe relative path");
        }
        Ok(Self(value))
    }
}

impl From<RelativePath> for String {
    fn from(value: RelativePath) -> String {
        value.0
    }
}

impl fmt::Display for RelativePath {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Deserialize, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Source {
    Remote,
    Microphone,
}

#[derive(Debug, Serialize)]
pub struct Meeting<'a> {
    pub id: &'a str,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub title: Option<&'a str>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub application: Option<&'a str>,
    pub started_at: String,
    pub ended_at: String,
    pub duration_ms: u64,
    pub recording_filename: &'a str,
}

#[derive(Debug, Serialize)]
pub struct Audio {
    pub role: Source,
    pub path: String,
    pub sample_rate: u32,
    pub channels: u16,
}

#[derive(Debug, Serialize)]
pub struct TranscriptInput {
    pub path: String,
    pub language: Option<String>,
}

#[derive(Debug, Serialize)]
pub struct Frame {
    pub timestamp_ms: u64,
    pub path: String,
}

#[derive(Debug, Serialize)]
pub struct Destination {
    pub id: String,
    pub label: String,
}

#[derive(Debug, Serialize)]
pub struct FilesReport<'a> {
    pub path: String,
    pub filename: &'a RelativePath,
    pub media_type: &'a str,
    pub size_bytes: u64,
    pub metadata: &'a ReportMetadata,
    pub destination: &'a str,
    pub placed_path: String,
}

#[derive(Debug, Serialize)]
pub struct FilesTranscript {
    pub path: String,
}

#[derive(Debug, Serialize)]
pub struct FilesRecording<'a> {
    pub path: String,
    pub filename: &'a str,
    pub size_bytes: u64,
    pub sha256: &'a str,
}

#[derive(Debug, Serialize)]
#[serde(untagged)]
pub enum Inputs<'a> {
    Transcribe {
        audio: &'a [Audio],
        output_dir: &'a str,
    },
    Generate {
        transcript: TranscriptInput,
        frames: &'a [Frame],
        generator_dir: &'a str,
        output_dir: &'a str,
    },
    Destination {
        artifact: &'a Artifact,
        metadata: &'a ReportMetadata,
        destinations: &'a [Destination],
    },
    Files {
        report: FilesReport<'a>,
        transcript: Option<FilesTranscript>,
        recording: FilesRecording<'a>,
        destinations: &'a [Destination],
    },
}

impl Inputs<'_> {
    pub fn stage(&self) -> Stage {
        match self {
            Self::Transcribe { .. } => Stage::Transcribe,
            Self::Generate { .. } => Stage::Minutes,
            Self::Destination { .. } => Stage::Destination,
            Self::Files { .. } => Stage::Files,
        }
    }
}

#[derive(Debug, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct FilesResponse {
    pub actions: Vec<FilesAction>,
}

#[derive(Debug, Deserialize, PartialEq, Eq)]
#[serde(tag = "op", rename_all = "snake_case", deny_unknown_fields)]
pub enum FilesAction {
    Place {
        source: FilesSource,
        destination: String,
        path: RelativePath,
    },
    Uploaded {
        url: String,
    },
    Delete {
        target: DeleteTarget,
        sha256: String,
    },
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum FilesSource {
    Report,
    Transcript,
    RecordingCopy,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum DeleteTarget {
    Recording,
}

#[derive(Debug, Serialize)]
pub struct Request<'a> {
    pub version: u8,
    pub stage: Stage,
    pub meeting: Meeting<'a>,
    pub settings: &'a Map<String, Value>,
    #[serde(flatten)]
    pub inputs: Inputs<'a>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Success<T> {
    version: u8,
    stage: Stage,
    result: T,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Failure {
    version: u8,
    stage: Stage,
    error: ScriptError,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct ScriptError {
    code: String,
    message: String,
    retryable: bool,
}

pub fn response<T: serde::de::DeserializeOwned>(bytes: &[u8], stage: Stage, exit: i32) -> Result<Outcome<T>> {
    let check_header = |version, response_stage| {
        if version == VERSION && response_stage == stage {
            Ok(())
        } else {
            Err(Error::new("script responded with the wrong protocol version or stage"))
        }
    };
    if exit == 0 {
        let reply: Success<T> = serde_json::from_slice(bytes)?;
        check_header(reply.version, reply.stage)?;
        return Ok(Outcome::Done(reply.result));
    }
    let reply: Failure = serde_json::from_slice(bytes)?;
    check_header(reply.version, reply.stage)?;
    if exit < 0 || reply.error.code.trim().is_empty() || reply.error.message.trim().is_empty() {
        return Err(Error::new(format!("invalid script error response, exit code {exit}")));
    }
    Ok(Outcome::Failed {
        reason: format!("{}: {}", reply.error.code, reply.error.message)
            .chars()
            .take(1000)
            .collect(),
        will_repeat: !reply.error.retryable,
    })
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Transcribed {
    pub transcript: RelativePath,
}

#[derive(Debug, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct Transcript {
    pub version: u8,
    #[serde(deserialize_with = "nullable_language")]
    pub language: Option<String>,
    pub speakers: Vec<Speaker>,
    pub segments: Vec<Segment>,
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "optional_value"
    )]
    pub metadata: Option<Map<String, Value>>,
}

fn nullable_language<'de, D: serde::Deserializer<'de>>(
    deserializer: D,
) -> std::result::Result<Option<String>, D::Error> {
    Option::deserialize(deserializer)
}

fn optional_value<'de, D: serde::Deserializer<'de>, T: Deserialize<'de>>(
    deserializer: D,
) -> std::result::Result<Option<T>, D::Error> {
    T::deserialize(deserializer).map(Some)
}

#[derive(Debug, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct Speaker {
    pub id: String,
    pub source: Source,
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "optional_value"
    )]
    pub name: Option<String>,
}

#[derive(Debug, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct Segment {
    pub id: String,
    pub start_ms: u64,
    pub end_ms: u64,
    pub source: Source,
    pub speaker: String,
    pub text: String,
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "optional_value"
    )]
    pub confidence: Option<f64>,
}

impl Transcript {
    pub fn validate(&self) -> Result<()> {
        if self.version != VERSION
            || self
                .language
                .as_ref()
                .is_some_and(|language| language.trim().is_empty())
        {
            return Err(Error::new("invalid transcript version or language"));
        }
        let mut speakers = BTreeMap::new();
        for speaker in &self.speakers {
            if speaker.id.trim().is_empty() || speakers.insert(&speaker.id, speaker.source).is_some() {
                return Err(Error::new("empty or duplicate speaker ID in transcript"));
            }
        }
        let mut ids = BTreeSet::new();
        for segment in &self.segments {
            if segment.id.trim().is_empty()
                || !ids.insert(&segment.id)
                || segment.end_ms < segment.start_ms
                || speakers.get(&segment.speaker) != Some(&segment.source)
                || segment
                    .confidence
                    .is_some_and(|confidence| !(0.0..=1.0).contains(&confidence))
            {
                return Err(Error::new("invalid segment in transcript"));
            }
        }
        Ok(())
    }

    pub fn legacy_asr(&self, source: Source) -> Value {
        let labels: BTreeMap<_, _> = self
            .speakers
            .iter()
            .filter(|speaker| speaker.source == source)
            .enumerate()
            .map(|(index, speaker)| (&speaker.id, index))
            .collect();
        let mut seconds = BTreeMap::new();
        let chunks: Vec<_> = self.segments.iter().filter(|segment| segment.source == source).map(|segment| {
            let start = segment.start_ms as f64 / 1000.0;
            let end = segment.end_ms as f64 / 1000.0;
            *seconds.entry(&segment.speaker).or_insert(0.0) += end - start;
            json!({"timestamp": [start, end], "speaker_label": labels[&segment.speaker], "text": segment.text, "language": self.language})
        }).collect();
        let speakers: Map<_, _> = self
            .speakers
            .iter()
            .filter(|speaker| speaker.source == source)
            .map(|speaker| {
                (
                    labels[&speaker.id].to_string(),
                    json!({"seconds": seconds.get(&speaker.id).copied().unwrap_or_default(), "name": speaker.name}),
                )
            })
            .collect();
        json!({"chunks": chunks, "speakers": speakers, "languages": {"track": self.language}, "discarded": []})
    }

    pub fn from_legacy(remote: &Value, microphone: &Value) -> Result<Self> {
        let mut transcript = Transcript {
            version: VERSION,
            language: remote["languages"]["track"]
                .as_str()
                .or(microphone["languages"]["track"].as_str())
                .map(str::to_owned),
            speakers: Vec::new(),
            segments: Vec::new(),
            metadata: None,
        };
        let mut speakers = BTreeSet::new();
        for (source, track, prefix) in [
            (Source::Remote, remote, "remote"),
            (Source::Microphone, microphone, "microphone"),
        ] {
            let chunks = track["chunks"]
                .as_array()
                .ok_or_else(|| Error::new("legacy ASR has no chunks array"))?;
            for chunk in chunks {
                let label = match &chunk["speaker_label"] {
                    Value::String(label) => label.clone(),
                    Value::Number(label) => label.to_string(),
                    _ => "unknown".into(),
                };
                let speaker = format!("{prefix}:{label}");
                if speakers.insert(speaker.clone()) {
                    transcript.speakers.push(Speaker {
                        id: speaker.clone(),
                        source,
                        name: None,
                    });
                }
                let milliseconds = |value: &Value| {
                    value
                        .as_f64()
                        .filter(|seconds| *seconds >= 0.0)
                        .map(|seconds| (seconds * 1000.0).round() as u64)
                        .ok_or_else(|| Error::new("invalid legacy ASR timestamp"))
                };
                transcript.segments.push(Segment {
                    id: format!("{prefix}:{}", transcript.segments.len()),
                    start_ms: milliseconds(&chunk["timestamp"][0])?,
                    end_ms: milliseconds(&chunk["timestamp"][1])?,
                    source,
                    speaker,
                    text: chunk["text"]
                        .as_str()
                        .ok_or_else(|| Error::new("legacy ASR has no chunk text"))?
                        .into(),
                    confidence: None,
                });
            }
        }
        transcript.validate()?;
        Ok(transcript)
    }
}

#[derive(Debug, Default, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ReportMetadata {
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "optional_value"
    )]
    pub title: Option<String>,
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "optional_value"
    )]
    pub summary: Option<String>,
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "optional_value"
    )]
    pub participants: Option<Vec<String>>,
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "optional_value"
    )]
    pub tags: Option<Vec<String>>,
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "optional_value"
    )]
    pub custom: Option<Map<String, Value>>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Generated {
    pub artifact: ArtifactOutput,
    #[serde(default)]
    pub metadata: ReportMetadata,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ArtifactOutput {
    pub path: RelativePath,
    pub media_type: String,
}

pub fn valid_media_type(media_type: &str) -> bool {
    let token = |text: &str| {
        !text.is_empty()
            && text.len() <= 127
            && text
                .bytes()
                .all(|byte| byte.is_ascii_alphanumeric() || b"!#$&^_.+-".contains(&byte))
    };
    media_type
        .split_once('/')
        .is_some_and(|(kind, subtype)| token(kind) && token(subtype))
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Artifact {
    pub filename: RelativePath,
    pub media_type: String,
    pub size_bytes: u64,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct VerifiedArtifact {
    pub storage: RelativePath,
    pub artifact: Artifact,
    pub metadata: ReportMetadata,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Route {
    pub destination: String,
    pub path: RelativePath,
}

impl Route {
    pub fn adjacent_html(&self, recording: &str) -> bool {
        self.destination == RECORDINGS && self.path.as_str() == crate::decide::report_name(recording)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_response_must_agree_with_the_exit_status_and_the_request_header() {
        let success = br#"{"version":1,"stage":"transcribe","result":{"transcript":"nested/asr.json"}}"#;
        let refused =
            br#"{"version":1,"stage":"transcribe","error":{"code":"asr","message":"error","retryable":false}}"#;
        assert!(matches!(
            response::<Transcribed>(success, Stage::Transcribe, 0),
            Ok(Outcome::Done(_))
        ));
        assert!(response::<Transcribed>(success, Stage::Transcribe, 1).is_err());
        assert!(response::<Transcribed>(success, Stage::Minutes, 0).is_err());
        assert!(matches!(
            response::<Transcribed>(refused, Stage::Transcribe, 1),
            Ok(Outcome::Failed { will_repeat: true, .. })
        ));
        assert!(response::<Transcribed>(refused, Stage::Transcribe, 0).is_err());
        assert!(
            response::<Transcribed>(
                br#"{"version":1,"stage":"transcribe","result":{"transcript":"asr.json"},"error":null}"#,
                Stage::Transcribe,
                0
            )
            .is_err()
        );
    }

    #[test]
    fn files_responses_are_strict_and_files_requests_carry_a_null_transcript() {
        let action: FilesResponse = serde_json::from_str(
            r#"{"actions":[{"op":"place","source":"transcript","destination":"archive","path":"a.txt"},{"op":"uploaded","url":"https://example.invalid/x"},{"op":"delete","target":"recording","sha256":"abc"}]}"#,
        )
        .unwrap();
        assert_eq!(action.actions.len(), 3);
        for bad in [
            r#"{"actions":[],"extra":true}"#,
            r#"{"actions":[{"op":"remove","sha256":"a"}]}"#,
            r#"{"actions":[{"op":"place","source":"report","destination":"recordings","path":"a","extra":1}]}"#,
            r#"{"actions":[{"op":"uploaded","url":"x","retry":true}]}"#,
        ] {
            assert!(serde_json::from_str::<FilesResponse>(bad).is_err(), "{bad}");
        }
        let metadata = ReportMetadata::default();
        let filename = RelativePath::new("report.html").unwrap();
        let destinations = [Destination {
            id: "archive".into(),
            label: "Archive".into(),
        }];
        let settings = Map::new();
        let request = Request {
            version: VERSION,
            stage: Stage::Files,
            meeting: Meeting {
                id: "meeting",
                title: None,
                application: None,
                started_at: "2026-01-02T10:00:00Z".into(),
                ended_at: "2026-01-02T10:10:00Z".into(),
                duration_ms: 600_000,
                recording_filename: "rec.mp4",
            },
            settings: &settings,
            inputs: Inputs::Files {
                report: FilesReport {
                    path: "/attempt/report.html".into(),
                    filename: &filename,
                    media_type: "text/html",
                    size_bytes: 10,
                    metadata: &metadata,
                    destination: RECORDINGS,
                    placed_path: "/recordings/rec.html".into(),
                },
                transcript: None,
                recording: FilesRecording {
                    path: "/attempt/recording.mp4".into(),
                    filename: "rec.mp4",
                    size_bytes: 12,
                    sha256: "abc",
                },
                destinations: &destinations,
            },
        };
        let value = serde_json::to_value(&request).unwrap();
        assert_eq!(value["stage"], "files");
        assert!(value["transcript"].is_null());
        assert_eq!(value["recording"]["path"], "/attempt/recording.mp4");
    }

    #[test]
    fn a_transcript_must_name_its_language_and_use_speakers_in_the_same_track() {
        assert!(serde_json::from_value::<Transcript>(json!({"version": 1, "speakers": [], "segments": []})).is_err());
        let transcript: Transcript = serde_json::from_value(json!({
            "version": 1, "language": null,
            "speakers": [{"id": "one", "source": "remote"}],
            "segments": [{"id": "one", "start_ms": 0, "end_ms": 20, "source": "microphone", "speaker": "one", "text": "Hi"}]
        })).unwrap();
        assert!(transcript.validate().is_err());
    }
}
