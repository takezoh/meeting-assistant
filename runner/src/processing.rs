//! The real processing stages. The runner owns prepared inputs, verified artifacts and publication.

#[cfg(windows)]
use std::ffi::OsString;
use std::fs::{self, File};
use std::io::{self, Read, Seek, SeekFrom, Write};
use std::path::Path;
use std::time::{Duration, Instant};

use serde::{Serialize, de::DeserializeOwned};
use serde_json::{Value, json};

use crate::config::{self, StageConfig};
use crate::decide::{self, Stage};
use crate::error::{Context, Error, Result};
use crate::files::{self, basename, parent};
use crate::log;
use crate::platform::{self, Directory, ReadGrant, TrashResult};
use crate::protocol::{
    self, Artifact, Audio, DeleteTarget, FilesAction, FilesRecording, FilesReport, FilesResponse, FilesSource,
    FilesTranscript, Frame, Generated, Inputs, MAX_ARTIFACT, MAX_JSON, Meeting, RelativePath, Request, Route, Source,
    Transcribed, Transcript, TranscriptInput, VERSION, VerifiedArtifact,
};
use crate::runner::{AcceptedFiles, Outcome};
use crate::sha256::{Sha256, sha256_reader};
use crate::stages::{self, join};
use crate::state::{Delivery, Entry, FilesPlan, Placement, PlannedFilesAction, PlannedPlace, RecordingCopy};
use crate::system::HostSystem;
use crate::time::{parse_timestamp, timestamp};

const TRANSCRIPT: &str = "transcript.json";
const ASR: &str = "asr";
const SIDECARS: [(&str, Source); 2] = [
    ("asr_participants.json", Source::Remote),
    ("asr_me.json", Source::Microphone),
];
const TRANSCRIBE_TIMEOUT: Duration = Duration::from_secs(90 * 60);
const DESTINATION_TIMEOUT: Duration = Duration::from_secs(60);
const FILES_TIMEOUT: Duration = Duration::from_secs(90 * 60);
const MAX_UPLOADED_URL: usize = 2048;
const MAX_FRAME: u64 = 32 * 1024 * 1024;
const MAX_FRAMES: usize = 24 * 60;
#[cfg(windows)]
const MAX_CLAUDE_RESULT: usize = 1024 * 1024;

struct Attempt(String);

impl Attempt {
    fn new(parent: &str) -> Result<Self> {
        Ok(Self(files::make_temp_dir(parent, "attempt-")?))
    }

    fn directory(&self, name: &str) -> Result<String> {
        let dir = join(&self.0, name);
        Directory::ensure(Path::new(&dir))?;
        Ok(dir)
    }

    fn file(&self, name: &str) -> String {
        join(&self.0, name)
    }
}

impl Drop for Attempt {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

#[cfg(windows)]
#[derive(Default)]
struct WindowsStage {
    reads: Vec<String>,
    writes: Vec<String>,
    working_directory: String,
    environment: Vec<(OsString, OsString)>,
}

struct Execution<'a> {
    config: &'a StageConfig,
    timeout: Duration,
    #[cfg_attr(windows, allow(dead_code))]
    read_only: &'a [&'a str],
    generator: Option<&'a str>,
    output: Option<&'a str>,
    claude_plan: Option<Value>,
    #[cfg_attr(windows, allow(dead_code))]
    extra_read: &'a [ReadGrant],
    network: bool,
    should_stop: &'a dyn Fn() -> bool,
    #[cfg(windows)]
    attempt: Option<&'a Attempt>,
    #[cfg(windows)]
    windows: Option<WindowsStage>,
}

impl HostSystem {
    pub(super) fn processing_job_path(&self, recording: &str) -> Result<String> {
        require_leaf(recording)?;
        Ok(stages::job_dir(
            &join(&self.config.jobs_dir, ".processing-v1"),
            recording,
        ))
    }

    fn processing_job(&self, recording: &str) -> Result<String> {
        let job = self.processing_job_path(recording)?;
        Directory::ensure(Path::new(&job))?;
        Ok(job)
    }

    /// The transcript's path when the job's transcript is a regular file of its own.
    pub fn transcript_path(&self, recording: &str) -> Option<String> {
        let job = self.processing_job_path(recording).ok()?;
        let relative = RelativePath::new(format!("{ASR}/{TRANSCRIPT}")).ok()?;
        let root = Directory::open(Path::new(&job)).ok()?;
        root.trusted_input(&relative, u64::MAX).ok()?;
        Some(join(&join(&job, ASR), TRANSCRIPT))
    }

    pub(super) fn verified_recording(&self, name: &str, entry: &Entry) -> Result<String> {
        let root = Path::new(&self.recordings);
        let path = require_leaf(name)?;
        let input = Directory::open(root)?.trusted_input(&path, u64::MAX)?;
        let metadata = input.metadata()?;
        if (metadata.len(), platform::mtime(&metadata)) != (entry.size, entry.mtime) {
            return Err(Error::new("recording changed during processing"));
        }
        config::path_text(root.join(name))
    }

    fn run_processing<T: DeserializeOwned>(
        &self,
        recording: &str,
        entry: &Entry,
        inputs: Inputs<'_>,
        execution: Execution<'_>,
    ) -> Result<Outcome<T>> {
        let stage = inputs.stage();
        let name = stage_name(stage);
        let request = Request {
            version: VERSION,
            stage,
            meeting: meeting(recording, &entry.probe)?,
            settings: &execution.config.settings,
            inputs,
        };
        let input = serde_json::to_vec(&request)?;
        let standard = execution.config.script.is_none();
        #[cfg(not(windows))]
        let command = match &execution.config.script {
            Some(script) => platform::custom(
                script,
                execution.read_only,
                execution.generator,
                execution.output,
                execution.extra_read,
                execution.network,
            )?,
            None => self.standard_command(&execution, name)?,
        };
        let logs = self.logs(recording)?;
        let timer = Instant::now();
        #[cfg(windows)]
        let finished = if standard {
            let command = self.standard_command(&execution, name)?;
            platform::run(command, &input, execution.timeout, execution.should_stop, false)?
        } else {
            self.run_windows_custom(&execution, name, &input)?
        };
        #[cfg(not(windows))]
        let finished = platform::run(command, &input, execution.timeout, execution.should_stop, !standard)?;
        let Some(done) = finished else {
            return Ok(Outcome::Stopped);
        };
        fs::write(join(&logs, &format!("{name}.log")), &done.stderr)?;
        if stage == Stage::Minutes && standard {
            log_claude_result(&logs, &done, timer.elapsed())?;
        }
        let response = protocol::response(&done.stdout, stage, done.code);
        response.map_err(|error| {
            let message = String::from_utf8_lossy(&done.stderr);
            let detail: String = message.lines().last().unwrap_or("").chars().take(300).collect();
            Error::new(format!("{name} script exited with {}: {error} {detail}", done.code))
        })
    }

    fn standard_command(&self, execution: &Execution<'_>, name: &str) -> Result<std::process::Command> {
        let python = &self.config.venv_python;
        if !Path::new(python).is_absolute() {
            return Err(Error::new("venv_python must be absolute"));
        }
        let mut command = self.command(python);
        let script = join(&join(&self.skill_dir()?, "processing"), &format!("{name}.py"));
        command
            .args(platform::PYTHON_FLAGS)
            .arg(&script)
            .env_remove("MMR_STANDARD_GENERATE");
        if let Some(plan) = &execution.claude_plan {
            command.env("MMR_STANDARD_GENERATE", serde_json::to_string(plan)?);
        }
        if let Some(directory) = execution.generator.or(execution.output) {
            command.current_dir(directory);
        }
        Ok(command)
    }

    #[cfg(windows)]
    fn run_windows_custom(
        &self,
        execution: &Execution<'_>,
        name: &str,
        input: &[u8],
    ) -> Result<Option<platform::Completed>> {
        use crate::platform::windows::replacements;
        use crate::platform::windows::runtime;
        let script = execution
            .config
            .script
            .as_deref()
            .ok_or_else(|| Error::new("a replacement script is missing"))?;
        let attempt = execution
            .attempt
            .ok_or_else(|| Error::new("a replacement attempt is missing"))?;
        let stage = execution
            .windows
            .as_ref()
            .ok_or_else(|| Error::new("a replacement stage is missing"))?;
        let profile = replacements::active_profile()?;
        let layout = runtime::current_layout(&platform::support_dir())?;
        let script_dir = attempt.directory("script")?;
        let (kind, staged) = replacements::copy_script_to_attempt(&format!("{name}.script"), script, &script_dir)?;
        replacements::revoke_snapshot_grants(&self.config.staging_dir, profile.sid())?;
        let mut reads = stage.reads.clone();
        reads.push(script_dir.clone());
        let _grants = replacements::GrantGuard::apply(profile.sid(), &reads, &stage.writes)?;
        let working_directory = if stage.working_directory.is_empty() {
            script_dir
        } else {
            stage.working_directory.clone()
        };
        replacements::run_confined_script(
            &profile,
            &layout,
            kind,
            &staged,
            &working_directory,
            stage.environment.clone(),
            input,
            execution.timeout,
            execution.should_stop,
            execution.network,
        )
    }

    pub(super) fn transcribe(&self, recording: &str, entry: &Entry, should_stop: &dyn Fn() -> bool) -> Result<Outcome> {
        let extra_read = self.processing.read_grants()?;
        let job = self.processing_job(recording)?;
        let recording_path = self.verified_recording(recording, entry)?;
        let scripts = join(&self.skill_dir()?, "scripts");
        let [audio_step, frame_step] =
            stages::stage1_steps(&recording_path, &entry.probe, &self.config.venv_python, &scripts)?;
        let logs = self.logs(recording)?;
        let asr = join(&job, ASR);
        if !Path::new(&asr).exists() {
            let audio = [("participants.wav", Source::Remote), ("me.wav", Source::Microphone)];
            let root = Directory::open(Path::new(&job))?;
            let is_ready = |name| -> bool {
                RelativePath::new(name)
                    .and_then(|path| root.trusted_input(&path, u64::MAX))
                    .is_ok()
            };
            if !audio.iter().all(|(name, _)| is_ready(*name))
                && let Some(outcome) = self.run_step(&job, &logs, &audio_step, should_stop)?
            {
                return Ok(outcome);
            }
            let audio: Vec<_> = audio
                .into_iter()
                .map(|(name, role)| {
                    root.trusted_input(&RelativePath::new(name)?, u64::MAX)?;
                    Ok(Audio {
                        role,
                        path: join(&job, name),
                        sample_rate: 16_000,
                        channels: 1,
                    })
                })
                .collect::<Result<_>>()?;
            let attempt = Attempt::new(&job)?;
            let output = attempt.directory("output")?;
            #[cfg(windows)]
            let audio = if self.processing.transcribe.script.is_some() {
                use crate::platform::windows::winfs;
                let input_dir = attempt.directory("input")?;
                let mut staged = Vec::with_capacity(audio.len());
                for input in &audio {
                    let name = basename(&input.path);
                    let target = join(&input_dir, &name);
                    winfs::copy_file(Path::new(&input.path), Path::new(&target), false)?;
                    staged.push(Audio {
                        role: input.role,
                        path: target,
                        sample_rate: input.sample_rate,
                        channels: input.channels,
                    });
                }
                staged
            } else {
                audio
            };
            let paths: Vec<_> = audio.iter().map(|input| input.path.as_str()).collect();
            #[cfg(windows)]
            let windows_stage = if self.processing.transcribe.script.is_some() {
                use crate::platform::windows::replacements;
                let input_dir = attempt.directory("input")?;
                let scratch = attempt.directory("scratch")?;
                let read_root = replacements::snapshot_reads(&self.config.staging_dir, &extra_read)?;
                let mut reads = vec![input_dir];
                let mut environment = vec![(OsString::from("TMPDIR"), OsString::from(&scratch))];
                if let Some(root) = read_root {
                    environment.push((OsString::from("MMR_TRANSCRIBE_READ_ROOT"), OsString::from(&root)));
                    reads.push(root);
                }
                Some(WindowsStage {
                    reads,
                    writes: vec![output.clone(), scratch],
                    working_directory: output.clone(),
                    environment,
                })
            } else {
                None
            };
            let result = self.run_processing::<Transcribed>(
                recording,
                entry,
                Inputs::Transcribe {
                    audio: &audio,
                    output_dir: &output,
                },
                Execution {
                    config: &self.processing.transcribe,
                    timeout: TRANSCRIBE_TIMEOUT,
                    read_only: &paths,
                    generator: None,
                    output: Some(&output),
                    claude_plan: None,
                    extra_read: &extra_read,
                    network: false,
                    should_stop,
                    #[cfg(windows)]
                    attempt: Some(&attempt),
                    #[cfg(windows)]
                    windows: windows_stage,
                },
            )?;
            let result = match result {
                Outcome::Done(result) => result,
                Outcome::Stopped => return Ok(Outcome::Stopped),
                Outcome::Waiting(reason) => return Ok(Outcome::Waiting(reason)),
                Outcome::Failed { reason, will_repeat } => return Ok(Outcome::Failed { reason, will_repeat }),
            };
            let output = Directory::open(Path::new(&output))?;
            let transcript: Transcript = read_json(&output, &result.transcript)?;
            transcript.validate()?;
            let prepared = attempt.directory("prepared")?;
            write_json(&join(&prepared, TRANSCRIPT), &transcript)?;
            if self.processing.transcribe.script.is_none() {
                for (name, _) in SIDECARS {
                    let sidecar: Value = read_json(&output, &RelativePath::new(name)?)?;
                    if !sidecar["chunks"].is_array() || !sidecar["speakers"].is_object() {
                        return Err(Error::new(format!("invalid standard ASR sidecar {name}")));
                    }
                    write_json(&join(&prepared, name), &sidecar)?;
                }
            }
            files::replace(&prepared, &asr)?;
        }
        let frames = join(&job, "minutes");
        if !Path::new(&frames).exists()
            && let Some(outcome) = self.run_step(&job, &logs, &frame_step, should_stop)?
        {
            return Ok(outcome);
        }
        Directory::open(Path::new(&frames))?;
        Ok(Outcome::Done(join(&asr, TRANSCRIPT)))
    }

    pub(super) fn generate(&self, recording: &str, entry: &Entry) -> Result<Outcome<VerifiedArtifact>> {
        let standard = self.processing.generate.script.is_none();
        #[cfg(windows)]
        if standard {
            platform::windows::preflight_generation()?;
            let check_job = self.processing_job_path(recording)?;
            crate::stages::check_stage2_path("job", &check_job)?;
        }
        let job = self.processing_job(recording)?;
        let recording_path = self.verified_recording(recording, entry)?;
        let legacy = stages::job_dir(&self.config.jobs_dir, recording);
        let legacy = Path::new(&legacy);
        let attempt = Attempt::new(&job)?;
        let generator = attempt.directory("generator")?;
        let output = attempt.directory("output")?;
        let fresh_inputs = attempt.directory("inputs")?;
        let asr = join(&job, ASR);
        let (transcript, raw_asr) = if Path::new(&asr).exists() {
            let root = Directory::open(Path::new(&asr))?;
            let transcript: Transcript = read_json(&root, &RelativePath::new(TRANSCRIPT)?)?;
            let raw = if standard && Path::new(&join(&asr, SIDECARS[0].0)).exists() {
                Some(read_asr(&root)?)
            } else {
                None
            };
            (transcript, raw)
        } else {
            let raw = read_asr(&Directory::open(legacy)?)?;
            let transcript = Transcript::from_legacy(&raw[0], &raw[1])?;
            (transcript, standard.then_some(raw))
        };
        transcript.validate()?;
        let transcript_path = join(&fresh_inputs, TRANSCRIPT);
        write_json(&transcript_path, &transcript)?;
        let frames_path = join(&job, "minutes");
        let frames_dir = if Path::new(&frames_path).exists() {
            Path::new(&frames_path).to_path_buf()
        } else {
            legacy.join("minutes")
        };
        let frame_output = join(if standard { &generator } else { &fresh_inputs }, "minutes");
        Directory::ensure(Path::new(&frame_output))?;
        let frames = load_frames(&frames_dir, &frame_output)?;
        let mut read_only: Vec<_> = frames.iter().map(|frame| frame.path.as_str()).collect();
        read_only.push(&transcript_path);
        #[cfg(windows)]
        let mut windows_plan: Option<platform::windows::stage2::WindowsClaudePlan> = None;
        let claude_plan = if standard {
            let raw = raw_asr.unwrap_or_else(|| SIDECARS.map(|(_, source)| transcript.legacy_asr(source)));
            for ((name, _), asr) in SIDECARS.into_iter().zip(raw) {
                write_json(&join(&generator, name), &asr)?;
            }
            let mut probe = entry.probe.clone();
            let video = join(&generator, &stages::job_recording_name(recording));
            if let Some(fields) = probe.as_object_mut() {
                fields.insert("file".into(), json!(video));
            }
            write_json(&join(&generator, "probe.json"), &probe)?;
            if !entry.probe["video"].is_null() {
                self.video_only(&recording_path, &video, entry)?;
            }
            let options = self.processing.generate_options();
            for (name, content) in [
                (stages::INSTRUCTIONS, options.instructions.as_deref()),
                (stages::TEMPLATE, options.template.as_deref()),
            ] {
                if let Some(content) = content {
                    let path = join(&generator, name);
                    let mut file = platform::create_private_file(&path).context(|| format!("creating {path}"))?;
                    file.write_all(content.as_bytes())
                        .context(|| format!("writing {path}"))?;
                }
            }
            let skill = self.skill_dir()?;
            let settings_file = attempt.file("claude-settings.json");
            #[cfg(windows)]
            {
                let cache_dir = attempt.directory("cache")?;
                platform::windows::stage2::seed_lexicon(&cache_dir)?;
                let value = platform::claude_plan(
                    &self.config,
                    &skill,
                    recording,
                    &entry.probe,
                    &generator,
                    &video,
                    &settings_file,
                    options,
                )?;
                windows_plan = Some(serde_json::from_value(value)?);
                None
            }
            #[cfg(not(windows))]
            {
                Some(platform::claude_plan(
                    &self.config,
                    &skill,
                    recording,
                    &entry.probe,
                    &generator,
                    &video,
                    &settings_file,
                    options,
                )?)
            }
        } else {
            None
        };
        let timeout =
            Duration::try_from_secs_f64(self.config.stage2_timeout_min * 60.0).unwrap_or(Duration::from_secs(90 * 60));
        #[cfg(windows)]
        if let Some(plan) = windows_plan {
            return self.finish_windows_generation(recording, &job, &plan, timeout);
        }
        #[cfg(windows)]
        let windows_stage = if self.processing.generate.script.is_some() {
            let scratch = attempt.directory("scratch")?;
            Some(WindowsStage {
                reads: vec![fresh_inputs.clone(), generator.clone()],
                writes: vec![output.clone(), scratch.clone()],
                working_directory: generator.clone(),
                environment: vec![(OsString::from("TMPDIR"), OsString::from(&scratch))],
            })
        } else {
            None
        };
        let result = self.run_processing::<Generated>(
            recording,
            entry,
            Inputs::Generate {
                transcript: TranscriptInput {
                    path: transcript_path.clone(),
                    language: transcript.language,
                },
                frames: &frames,
                generator_dir: &generator,
                output_dir: &output,
            },
            Execution {
                config: &self.processing.generate,
                timeout,
                read_only: &read_only,
                generator: Some(&generator),
                output: Some(&output),
                claude_plan,
                extra_read: &[],
                network: false,
                should_stop: &|| false,
                #[cfg(windows)]
                attempt: Some(&attempt),
                #[cfg(windows)]
                windows: windows_stage,
            },
        )?;
        let generated = match result {
            Outcome::Done(generated) => generated,
            Outcome::Failed { reason, will_repeat } => return Ok(Outcome::Failed { reason, will_repeat }),
            Outcome::Waiting(reason) => return Ok(Outcome::Waiting(reason)),
            Outcome::Stopped => unreachable!("generation does not pause"),
        };
        if !protocol::valid_media_type(&generated.artifact.media_type) {
            return Err(Error::new("artifact media_type must be a MIME type"));
        }
        let output = Directory::open(Path::new(&output))?;
        let artifact_file = output.trusted_input(&generated.artifact.path, MAX_ARTIFACT)?;
        let verified_root = join(&job, "verified");
        Directory::ensure(Path::new(&verified_root))?;
        let storage = files::make_temp_dir(&verified_root, "artifact-")?;
        let filename = RelativePath::new(generated.artifact.path.filename())?;
        let size = match copy_new(artifact_file, &join(&storage, "content"), MAX_ARTIFACT) {
            Ok(size) => size,
            Err(error) => {
                let _ = fs::remove_dir_all(&storage);
                return Err(error);
            }
        };
        Ok(Outcome::Done(VerifiedArtifact {
            storage: RelativePath::new(Path::new(&storage).file_name().unwrap().to_string_lossy().into_owned())?,
            artifact: Artifact {
                filename,
                media_type: generated.artifact.media_type,
                size_bytes: size,
            },
            metadata: generated.metadata,
        }))
    }

    #[cfg(windows)]
    fn finish_windows_generation(
        &self,
        recording: &str,
        job: &str,
        plan: &platform::windows::stage2::WindowsClaudePlan,
        timeout: Duration,
    ) -> Result<Outcome<VerifiedArtifact>> {
        let logs = self.logs(recording)?;
        Directory::ensure(Path::new(&plan.working_dir))?;
        Directory::ensure(Path::new(&plan.temp_dir))?;
        let mut command = self.command(&self.config.claude);
        command
            .args(plan.argv.iter().skip(1))
            .current_dir(&plan.working_dir)
            .env("TEMP", &plan.temp_dir)
            .env("TMP", &plan.temp_dir)
            .env("TMPDIR", &plan.temp_dir);
        let timer = Instant::now();
        let finished = platform::run(command, b"", timeout, &|| false, false)?;
        let Some(done) = finished else {
            return Ok(Outcome::Stopped);
        };
        fs::write(join(&logs, "generate.log"), &done.stderr)?;
        if done.stdout.len() > MAX_CLAUDE_RESULT {
            return Ok(Outcome::Failed {
                reason: "generation_failed: Claude result exceeds the size limit".into(),
                will_repeat: false,
            });
        }
        let result: Value = match serde_json::from_slice(&done.stdout) {
            Ok(result) => result,
            Err(_) => {
                return Ok(Outcome::Failed {
                    reason: format!(
                        "generation_failed: Claude printed no valid JSON result (exit {})",
                        done.code
                    ),
                    will_repeat: false,
                });
            }
        };
        if !result.is_object() {
            return Ok(Outcome::Failed {
                reason: "generation_failed: Claude result must be a JSON object".into(),
                will_repeat: false,
            });
        }
        log_windows_claude_result(&logs, &result, done.code, timer.elapsed())?;
        let subtype = result.get("subtype").and_then(Value::as_str);
        if subtype == Some("error_max_budget_usd") {
            return Ok(Outcome::Failed {
                reason: "budget_exceeded: Claude reached the configured spending limit".into(),
                will_repeat: true,
            });
        }
        if done.code != 0 || subtype != Some("success") || result.get("is_error") == Some(&Value::Bool(true)) {
            return Ok(Outcome::Failed {
                reason: format!(
                    "generation_failed: Claude ended with {} (exit {})",
                    subtype.unwrap_or("no subtype"),
                    done.code
                ),
                will_repeat: false,
            });
        }
        if !protocol::valid_media_type(&plan.media_type) {
            return Err(Error::new("artifact media_type must be a MIME type"));
        }
        let report_name = basename(&plan.expected_report);
        let relative = RelativePath::new(report_name)?;
        let generator_directory = Directory::open(Path::new(&plan.generator_dir))?;
        let artifact_file = generator_directory.trusted_input(&relative, MAX_ARTIFACT)?;
        let verified_root = join(job, "verified");
        Directory::ensure(Path::new(&verified_root))?;
        let storage = files::make_temp_dir(&verified_root, "artifact-")?;
        let size = match copy_new(artifact_file, &join(&storage, "content"), MAX_ARTIFACT) {
            Ok(size) => size,
            Err(error) => {
                let _ = fs::remove_dir_all(&storage);
                return Err(error);
            }
        };
        Ok(Outcome::Done(VerifiedArtifact {
            storage: RelativePath::new(Path::new(&storage).file_name().unwrap().to_string_lossy().into_owned())?,
            artifact: Artifact {
                filename: relative,
                media_type: plan.media_type.clone(),
                size_bytes: size,
            },
            metadata: Default::default(),
        }))
    }

    fn video_only(&self, recording: &str, target: &str, entry: &Entry) -> Result<()> {
        let mut command = self.command("ffmpeg");
        command.args([
            "-nostdin",
            "-v",
            "error",
            "-i",
            recording,
            "-map",
            "0:v:0",
            "-c:v",
            "copy",
            "-an",
            "-sn",
            "-dn",
            "-map_metadata",
            "-1",
            "-map_chapters",
            "-1",
            "-movflags",
            "use_metadata_tags",
        ]);
        if let Some(app) = entry.probe["meeting_assistant"]["app"].as_str() {
            command.args(["-metadata", &format!("com.meeting-assistant.app={app}")]);
        }
        command.arg(target);
        let done = platform::run(command, b"", Duration::from_secs(15 * 60), &|| false, false)?
            .expect("video-only copy does not pause");
        if done.code != 0 {
            return Err(Error::new(format!(
                "could not prepare video-only view: {}",
                String::from_utf8_lossy(&done.stderr)
                    .chars()
                    .take(1000)
                    .collect::<String>()
            )));
        }
        let _ = Directory::open(Path::new(&parent(target)))?
            .trusted_input(&require_leaf(basename(target).as_str())?, u64::MAX)?;
        Ok(())
    }

    pub(super) fn destination(
        &self,
        recording: &str,
        entry: &Entry,
        artifact: &VerifiedArtifact,
    ) -> Result<Outcome<Route>> {
        let destinations = self.processing.destinations();
        #[cfg(windows)]
        let destination_attempt = if self.processing.destination.script.is_some() {
            let job = self.processing_job(recording)?;
            Some(Attempt::new(&job)?)
        } else {
            None
        };
        #[cfg(windows)]
        let windows_stage = self.processing.destination.script.is_some().then(WindowsStage::default);
        let result: Outcome<Route> = self.run_processing(
            recording,
            entry,
            Inputs::Destination {
                artifact: &artifact.artifact,
                metadata: &artifact.metadata,
                destinations: &destinations,
            },
            Execution {
                config: &self.processing.destination,
                timeout: DESTINATION_TIMEOUT,
                read_only: &[],
                generator: None,
                output: None,
                claude_plan: None,
                extra_read: &[],
                network: false,
                should_stop: &|| false,
                #[cfg(windows)]
                attempt: destination_attempt.as_ref(),
                #[cfg(windows)]
                windows: windows_stage,
            },
        )?;
        if self.processing.destination.script.is_none()
            && let Outcome::Done(route) = &result
            && let Err(error) = config::validate_expanded_destination_path(&route.path)
        {
            return Ok(Outcome::Failed {
                reason: format!("invalid destination path: {error}"),
                will_repeat: false,
            });
        }
        Ok(result)
    }

    pub(super) fn publish(
        &self,
        recording: &str,
        entry: &Entry,
        artifact: &VerifiedArtifact,
        route: &Route,
        placement: &Placement,
    ) -> Result<Outcome<String>> {
        self.verified_recording(recording, entry)?;
        let job = self.processing_job_path(recording)?;
        let id = artifact_id(artifact)?;
        let stored = Directory::open(&Path::new(&job).join("verified").join(id))?;
        let input = stored.trusted_input(&RelativePath::new("content")?, MAX_ARTIFACT)?;
        if input.metadata()?.len() != artifact.artifact.size_bytes {
            return Err(Error::new("verified artifact changed size"));
        }
        let root = &placement.root;
        let directory = match Directory::open(Path::new(root)) {
            Ok(directory) => directory,
            Err(error) => {
                return Ok(Outcome::Waiting(format!(
                    "destination root {root} is not available: {error}"
                )));
            }
        };
        if placement.make_parents {
            directory.ensure_relative_parents(&route.path)?;
        }
        directory.publish(&route.path, id, input, artifact.artifact.size_bytes)?;
        Ok(Outcome::Done(join(root, route.path.as_str())))
    }

    pub(super) fn publish_copy(
        &self,
        recording: &str,
        entry: &Entry,
        artifact: &VerifiedArtifact,
        copy: &RecordingCopy,
        placement: &Placement,
    ) -> Result<Outcome<String>> {
        let recordings = Directory::open(Path::new(&self.recordings))?;
        let leaf = require_leaf(recording)?;
        let source = recordings.trusted_input(&leaf, u64::MAX)?;
        let metadata = source.metadata()?;
        let size = metadata.len();
        let mtime = platform::mtime(&metadata);
        if (size, mtime) != (entry.size, entry.mtime) {
            return Err(Error::new("recording changed during processing"));
        }
        let root = &placement.root;
        let directory = match Directory::open(Path::new(root)) {
            Ok(directory) => directory,
            Err(error) => {
                return Ok(Outcome::Waiting(format!(
                    "destination root {root} is not available: {error}"
                )));
            }
        };
        let id = copy_id(artifact)?;
        directory.publish_recording(&copy.path, &id, source, size, mtime)?;
        Ok(Outcome::Done(join(root, copy.path.as_str())))
    }

    pub(super) fn clear_placement_files(
        &self,
        artifact: &VerifiedArtifact,
        route: &Route,
        placement: &Placement,
        sealed: bool,
    ) -> Result<()> {
        if let Some(directory) = Directory::open_if_exists(Path::new(&placement.root))? {
            directory.clean_publication(&route.path, artifact_id(artifact)?, sealed)?;
            if let Some(copy) = &placement.copy {
                directory.clean_publication(&copy.path, &copy_id(artifact)?, sealed)?;
            }
        }
        Ok(())
    }

    pub(super) fn files_configured(&self) -> bool {
        self.processing.files.stage.script.is_some()
    }

    pub(super) fn run_files(
        &self,
        recording: &str,
        entry: &Entry,
        delivery: &Delivery,
        should_stop: &dyn Fn() -> bool,
    ) -> Result<Outcome<AcceptedFiles>> {
        let Some(completion) = entry.completed.as_ref() else {
            return Ok(Outcome::Failed {
                reason: "files stage requires a completion record".into(),
                will_repeat: true,
            });
        };
        let Some(work) = entry.files.as_ref() else {
            return Ok(Outcome::Failed {
                reason: "files stage has no saved state".into(),
                will_repeat: true,
            });
        };
        if self.processing.files.stage.script.is_none() {
            return Ok(Outcome::Failed {
                reason: "files script is not configured".into(),
                will_repeat: true,
            });
        }
        let job = self.processing_job_path(recording)?;
        let attempt = Attempt::new(&job)?;
        let report_dir = attempt.directory("inputs/report")?;
        let recording_dir = attempt.directory("inputs/recording")?;
        let scratch = attempt.directory("scratch")?;

        let artifact_id_text = artifact_id(&delivery.artifact)?;
        let stored = Directory::open(&Path::new(&job).join("verified").join(artifact_id_text))?;
        let report_input = stored.trusted_input(&RelativePath::new("content")?, MAX_ARTIFACT)?;
        if report_input.metadata()?.len() != delivery.artifact.artifact.size_bytes {
            return Ok(Outcome::Failed {
                reason: "verified artifact changed size".into(),
                will_repeat: true,
            });
        }
        let report_path = join(&report_dir, delivery.artifact.artifact.filename.as_str());
        copy_new(report_input, &report_path, MAX_ARTIFACT)?;

        let transcript_path = match Directory::open_if_exists(&Path::new(&job).join(ASR)) {
            Err(error) => {
                return Ok(Outcome::Failed {
                    reason: format!("unsafe cached transcript: {error}"),
                    will_repeat: true,
                });
            }
            Ok(None) => None,
            Ok(Some(asr)) => {
                let relative = RelativePath::new(TRANSCRIPT)?;
                match asr.has_regular_file(&relative) {
                    Ok(false) => None,
                    Ok(true) => {
                        let file = match asr.trusted_input(&relative, MAX_JSON) {
                            Ok(file) => file,
                            Err(error) => {
                                return Ok(Outcome::Failed {
                                    reason: format!("unsafe cached transcript: {error}"),
                                    will_repeat: true,
                                });
                            }
                        };
                        let transcript_dir = attempt.directory("inputs/transcript")?;
                        let target = join(&transcript_dir, TRANSCRIPT);
                        copy_new(file, &target, MAX_JSON)?;
                        Some(target)
                    }
                    Err(error) => {
                        return Ok(Outcome::Failed {
                            reason: format!("unsafe cached transcript: {error}"),
                            will_repeat: true,
                        });
                    }
                }
            }
        };

        let leaf = require_leaf(recording)?;
        let recordings = match Directory::open(Path::new(&work.recordings_root)) {
            Ok(directory) => directory,
            Err(error) => {
                return Ok(Outcome::Failed {
                    reason: format!("recordings folder is not available: {error}"),
                    will_repeat: false,
                });
            }
        };
        let mut original = match recordings.trusted_input(&leaf, u64::MAX) {
            Ok(file) => file,
            Err(error) => {
                return Ok(Outcome::Failed {
                    reason: format!("recording is not available: {error}"),
                    will_repeat: false,
                });
            }
        };
        let before = original.metadata()?;
        if (before.len(), platform::mtime(&before)) != (entry.size, entry.mtime) {
            return Ok(Outcome::Failed {
                reason: "recording changed during processing".into(),
                will_repeat: true,
            });
        }
        let recording_path = join(&recording_dir, recording);
        let mut out =
            platform::create_private_file(&recording_path).context(|| format!("creating {recording_path}"))?;
        let mut hasher = Sha256::new();
        let mut buffer = [0u8; 64 * 1024];
        let mut copied = 0u64;
        let mut chunks = 0u32;
        loop {
            chunks = chunks.wrapping_add(1);
            // Every 16 MiB: stop copying when a recording starts, as the script would be stopped.
            if chunks.is_multiple_of(256) && should_stop() {
                return Ok(Outcome::Stopped);
            }
            let read = original.read(&mut buffer)?;
            if read == 0 {
                break;
            }
            out.write_all(&buffer[..read])?;
            hasher.update(&buffer[..read]);
            copied += read as u64;
            if copied > entry.size {
                return Ok(Outcome::Failed {
                    reason: "recording changed while staging it".into(),
                    will_repeat: true,
                });
            }
        }
        out.sync_all()?;
        let after = original.metadata()?;
        if copied != entry.size || after.len() != entry.size || platform::mtime(&after) != entry.mtime {
            return Ok(Outcome::Failed {
                reason: "recording changed while staging it".into(),
                will_repeat: true,
            });
        }
        let digest = hasher.hex();

        let mut read_only = vec![report_path.as_str(), recording_path.as_str()];
        if let Some(path) = &transcript_path {
            read_only.push(path.as_str());
        }
        let destinations = self.processing.destinations();
        let placed_path = match completion.root.as_deref() {
            Some(root) => join(root, completion.path.as_str()),
            None => completion.path.as_str().to_string(),
        };
        #[cfg(windows)]
        let windows_stage = {
            let inputs = attempt.directory("inputs")?;
            Some(WindowsStage {
                reads: vec![inputs],
                writes: vec![scratch.clone()],
                working_directory: scratch.clone(),
                environment: vec![(OsString::from("TMPDIR"), OsString::from(&scratch))],
            })
        };
        let result = self.run_processing::<FilesResponse>(
            recording,
            entry,
            Inputs::Files {
                report: FilesReport {
                    path: report_path.clone(),
                    filename: &delivery.artifact.artifact.filename,
                    media_type: &delivery.artifact.artifact.media_type,
                    size_bytes: delivery.artifact.artifact.size_bytes,
                    metadata: &delivery.artifact.metadata,
                    destination: &completion.destination,
                    placed_path,
                },
                transcript: transcript_path
                    .as_ref()
                    .map(|path| FilesTranscript { path: path.clone() }),
                recording: FilesRecording {
                    path: recording_path.clone(),
                    filename: recording,
                    size_bytes: entry.size,
                    sha256: &digest,
                },
                destinations: &destinations,
            },
            Execution {
                config: &self.processing.files.stage,
                timeout: FILES_TIMEOUT,
                read_only: &read_only,
                generator: None,
                output: Some(&scratch),
                claude_plan: None,
                extra_read: &[],
                network: self.processing.files.network,
                should_stop,
                #[cfg(windows)]
                attempt: Some(&attempt),
                #[cfg(windows)]
                windows: windows_stage,
            },
        )?;
        let response = match result {
            Outcome::Done(response) => response,
            Outcome::Failed { reason, will_repeat } => return Ok(Outcome::Failed { reason, will_repeat }),
            Outcome::Waiting(reason) => return Ok(Outcome::Waiting(reason)),
            Outcome::Stopped => return Ok(Outcome::Stopped),
        };
        match self.build_files_plan(recording, entry, &digest, transcript_path.is_some(), response) {
            Ok((plan, uploaded_urls)) => Ok(Outcome::Done(AcceptedFiles { plan, uploaded_urls })),
            Err(error) => Ok(Outcome::Failed {
                reason: format!("invalid files response: {error}"),
                will_repeat: true,
            }),
        }
    }

    fn build_files_plan(
        &self,
        recording: &str,
        entry: &Entry,
        digest: &str,
        transcript_supplied: bool,
        response: FilesResponse,
    ) -> Result<(FilesPlan, Vec<String>)> {
        let work = entry
            .files
            .as_ref()
            .ok_or_else(|| Error::new("files stage has no saved state"))?;
        let mut uploaded_urls = Vec::new();
        let mut actions = Vec::new();
        for action in response.actions {
            match action {
                FilesAction::Uploaded { url } => {
                    if url.trim().is_empty() {
                        return Err(Error::new("uploaded URL must be a nonempty string"));
                    }
                    if url.chars().any(char::is_control) {
                        return Err(Error::new("uploaded URL must not contain control characters"));
                    }
                    if url.len() > MAX_UPLOADED_URL {
                        return Err(Error::new(format!(
                            "uploaded URL must be at most {MAX_UPLOADED_URL} bytes"
                        )));
                    }
                    uploaded_urls.push(url);
                }
                FilesAction::Delete {
                    target: DeleteTarget::Recording,
                    sha256,
                } => actions.push(PlannedFilesAction::Delete { sha256 }),
                FilesAction::Place {
                    source,
                    destination,
                    path,
                } => {
                    if source == FilesSource::Transcript && !transcript_supplied {
                        return Err(Error::new("place source transcript is not available"));
                    }
                    config::validate_expanded_destination_path(&path)
                        .map_err(|error| Error::new(format!("place path {path:?}: {error}")))?;
                    let configured = self.processing.root(&destination)?;
                    let root = config::resolve_root(configured)
                        .map_err(|error| Error::new(format!("destination {destination:?}: {error}")))?;
                    if place_replaces_original(&root, path.as_str(), &work.recordings_root, recording) {
                        return Err(Error::new(format!(
                            "place path {path} would replace the original recording"
                        )));
                    }
                    actions.push(PlannedFilesAction::Place(PlannedPlace {
                        source,
                        destination,
                        root,
                        path,
                    }));
                }
            }
        }
        let (mut places, deletes): (Vec<_>, Vec<_>) = actions
            .into_iter()
            .partition(|action| matches!(action, PlannedFilesAction::Place(_)));
        places.extend(deletes);
        Ok((
            FilesPlan {
                sha256: digest.to_string(),
                allow_delete_recording: self.processing.files.allow_delete_recording,
                actions: places,
            },
            uploaded_urls,
        ))
    }

    pub(super) fn place_files_input(
        &self,
        recording: &str,
        entry: &Entry,
        artifact: &VerifiedArtifact,
        plan: &FilesPlan,
        index: usize,
        action: &PlannedPlace,
    ) -> Result<Outcome<()>> {
        let approved = self.processing.root(&action.destination)?;
        let current_root = config::resolve_root(approved)?;
        if !same_files_path(&current_root, &action.root) {
            return Err(Error::new(format!(
                "destination {:?} no longer maps to its pinned root {}",
                action.destination, action.root
            )));
        }
        let directory = match Directory::open(Path::new(&action.root)) {
            Ok(directory) => directory,
            Err(error) => {
                return Ok(Outcome::Waiting(format!(
                    "destination root {} is not available: {error}",
                    action.root
                )));
            }
        };
        let receipt = files_place_id(artifact, index)?;
        match action.source {
            FilesSource::Report => {
                let job = self.processing_job_path(recording)?;
                let stored = Directory::open(&Path::new(&job).join("verified").join(artifact_id(artifact)?))?;
                let input = stored.trusted_input(&RelativePath::new("content")?, MAX_ARTIFACT)?;
                if input.metadata()?.len() != artifact.artifact.size_bytes {
                    return Err(Error::new("verified artifact changed size"));
                }
                directory.publish(&action.path, &receipt, input, artifact.artifact.size_bytes)?;
            }
            FilesSource::Transcript => {
                let job = self.processing_job_path(recording)?;
                let asr = Directory::open(&Path::new(&job).join(ASR))?;
                let input = asr.trusted_input(&RelativePath::new(TRANSCRIPT)?, MAX_JSON)?;
                let size = input.metadata()?.len();
                directory.publish(&action.path, &receipt, input, size)?;
            }
            FilesSource::RecordingCopy => {
                let work = entry
                    .files
                    .as_ref()
                    .ok_or_else(|| Error::new("files stage has no pinned recordings folder"))?;
                let recordings = Directory::open(Path::new(&work.recordings_root))?;
                let leaf = require_leaf(recording)?;
                let mut source = recordings.trusted_input(&leaf, u64::MAX)?;
                let before = source.metadata()?;
                let size = before.len();
                let mtime = platform::mtime(&before);
                if (size, mtime) != (entry.size, entry.mtime) {
                    return Err(Error::new("recording changed during processing"));
                }
                let (digest, count) = sha256_reader(&mut source)?;
                if count != entry.size || !digest.eq_ignore_ascii_case(&plan.sha256) {
                    return Err(Error::new("recording changed since the files script ran"));
                }
                let after = source.metadata()?;
                if (after.len(), platform::mtime(&after)) != (entry.size, entry.mtime) {
                    return Err(Error::new("recording changed during processing"));
                }
                source.seek(SeekFrom::Start(0))?;
                directory.publish_recording_with_sha256(&action.path, &receipt, source, size, mtime, &plan.sha256)?;
            }
        }
        Ok(Outcome::Done(()))
    }

    pub(super) fn clean_files_receipt(
        &self,
        artifact: &VerifiedArtifact,
        action: &PlannedPlace,
        index: usize,
        sealed: bool,
    ) -> Result<()> {
        if let Some(directory) = Directory::open_if_exists(Path::new(&action.root))? {
            directory.clean_publication(&action.path, &files_place_id(artifact, index)?, sealed)?;
        }
        Ok(())
    }

    pub(super) fn trash_recording(
        &self,
        recording: &str,
        entry: &Entry,
        plan: &FilesPlan,
        requested_sha256: &str,
    ) -> TrashResult {
        let refuse = |message: &str| TrashResult::Refused(message.to_string());
        if self.processing.files.stage.script.is_none() {
            return refuse("the files stage is not configured");
        }
        if !self.processing.files.allow_delete_recording {
            return refuse("deleting the recording is not enabled");
        }
        if !plan.allow_delete_recording {
            return refuse("the files plan does not allow deleting the recording");
        }
        let Some(completion) = entry.completed.as_ref() else {
            return refuse("no completion record");
        };
        let Some(work) = entry.files.as_ref() else {
            return refuse("no files state");
        };
        if !valid_sha256(requested_sha256) {
            return refuse("the delete sha256 must be 64 hexadecimal digits");
        }
        if !requested_sha256.eq_ignore_ascii_case(&plan.sha256) {
            return refuse("the delete sha256 does not match the staged recording");
        }
        if crate::runner::report_status(self, completion) != crate::runner::ReportStatus::Placed {
            return refuse("the primary report is not at its recorded place");
        }
        crate::platform::trash_recording(
            &work.recordings_root,
            recording,
            entry.size,
            entry.mtime,
            &plan.sha256,
            requested_sha256,
        )
    }

    /// Safe cached stage 1 outputs that stage 2 can read without stage 1 starting in a dirty job folder.
    pub(super) fn has_cached_stage1(&self, recording: &str) -> bool {
        let Ok(job) = self.processing_job_path(recording) else {
            return false;
        };
        let job = Path::new(&job);
        if Directory::open(job).is_err() {
            return false;
        }
        let asr_path = job.join(ASR);
        let Ok(asr) = Directory::open(&asr_path) else {
            return false;
        };
        let Ok(transcript_path) = RelativePath::new(TRANSCRIPT) else {
            return false;
        };
        let Ok(transcript) = read_json::<Transcript>(&asr, &transcript_path) else {
            return false;
        };
        if transcript.validate().is_err() {
            return false;
        }
        if self.processing.generate.script.is_none() {
            let Ok(sidecar_name) = RelativePath::new(SIDECARS[0].0) else {
                return false;
            };
            match asr.has_regular_file(&sidecar_name) {
                Ok(false) => {}
                Ok(true) => {
                    if read_asr(&asr).is_err() {
                        return false;
                    }
                }
                Err(_) => return false,
            }
        }
        let frames_path = job.join("minutes");
        let Ok(frames) = Directory::open(&frames_path) else {
            return false;
        };
        let Ok(entries) = fs::read_dir(&frames_path) else {
            return false;
        };
        for entry in entries {
            let Ok(entry) = entry else {
                return false;
            };
            let Some(filename) = entry.file_name().into_string().ok() else {
                continue;
            };
            let Some(number) = filename
                .strip_prefix("frame_")
                .and_then(|name| name.strip_suffix(".jpg"))
            else {
                continue;
            };
            let Ok(index) = number.parse::<u64>() else {
                return false;
            };
            if !(1..=MAX_FRAMES as u64).contains(&index) || filename != format!("frame_{index:04}.jpg") {
                return false;
            }
            let Ok(path) = RelativePath::new(&filename) else {
                return false;
            };
            if frames.trusted_input(&path, MAX_FRAME).is_err() {
                return false;
            }
        }
        true
    }

    pub(super) fn clear_job_residue(&self, recording: &str, keep: Option<&VerifiedArtifact>) -> Result<()> {
        let job = self.processing_job_path(recording)?;
        remove_stale_dirs(Path::new(&job), &["attempt-", ".tmp-"], None)?;
        remove_stale_dirs(
            &Path::new(&job).join("verified"),
            &["artifact-"],
            keep.map(artifact_id).transpose()?,
        )
    }
}

fn stage_name(stage: Stage) -> &'static str {
    match stage {
        Stage::Transcribe => "transcribe",
        Stage::Minutes => "generate",
        Stage::Destination => "destination",
        Stage::Files => "files",
    }
}

fn generated_name(name: &str, prefix: &str) -> bool {
    let Some(suffix) = name.strip_prefix(prefix) else {
        return false;
    };
    let mut parts = suffix.split('-');
    (0..3).all(|_| parts.next().is_some_and(|part| part.parse::<u32>().is_ok())) && parts.next().is_none()
}

fn files_place_id(artifact: &VerifiedArtifact, index: usize) -> Result<String> {
    Ok(format!("{}-files-{index}", artifact_id(artifact)?))
}

fn valid_sha256(text: &str) -> bool {
    text.len() == 64 && text.bytes().all(|byte| byte.is_ascii_hexdigit())
}

/// Whether a planned place would land on the original recording itself, comparing the full
/// paths built from their resolved roots.
fn place_replaces_original(destination_root: &str, place_path: &str, recordings_root: &str, recording: &str) -> bool {
    same_files_path(&join(destination_root, place_path), &join(recordings_root, recording))
}

fn normalize_files_path(path: &str) -> String {
    #[cfg(windows)]
    let path = path.replace('/', "\\");
    #[cfg(not(windows))]
    let path = path.to_string();
    #[cfg(any(target_os = "macos", windows))]
    let path = path.to_lowercase();
    path
}

fn same_files_path(left: &str, right: &str) -> bool {
    normalize_files_path(left) == normalize_files_path(right)
}

fn artifact_id(artifact: &VerifiedArtifact) -> Result<&str> {
    let id = artifact.storage.as_str();
    if !generated_name(id, "artifact-") {
        return Err(Error::new("invalid verified artifact storage name"));
    }
    Ok(id)
}

fn copy_id(artifact: &VerifiedArtifact) -> Result<String> {
    Ok(format!("{}-recording", artifact_id(artifact)?))
}

fn remove_stale_dirs(root: &Path, prefixes: &[&str], keep: Option<&str>) -> Result<()> {
    if Directory::open_if_exists(root)?.is_none() {
        return Ok(());
    }
    for entry in fs::read_dir(root)? {
        let entry = entry?;
        let name = entry.file_name();
        if let Some(name) = name.to_str()
            && Some(name) != keep
            && prefixes.iter().any(|prefix| generated_name(name, prefix))
            && entry.file_type()?.is_dir()
        {
            files::discard(&config::path_text(entry.path())?)?;
        }
    }
    Ok(())
}

fn require_leaf(name: &str) -> Result<RelativePath> {
    let path = RelativePath::new(name)?;
    if path.filename() != path.as_str() {
        return Err(Error::new("expected a single filename"));
    }
    Ok(path)
}

fn read_json<T: DeserializeOwned>(directory: &Directory, path: &RelativePath) -> Result<T> {
    let input = directory.trusted_input(path, MAX_JSON)?;
    let mut bytes = Vec::new();
    input.take(MAX_JSON + 1).read_to_end(&mut bytes)?;
    if bytes.len() as u64 > MAX_JSON {
        return Err(Error::new("JSON file exceeds the size limit"));
    }
    serde_json::from_slice(&bytes).context(|| format!("reading JSON from {path}"))
}

fn read_asr(root: &Directory) -> Result<[Value; 2]> {
    Ok([
        read_json(root, &RelativePath::new(SIDECARS[0].0)?)?,
        read_json(root, &RelativePath::new(SIDECARS[1].0)?)?,
    ])
}

fn write_json(path: &str, data: &impl Serialize) -> Result<()> {
    let mut file = platform::create_private_file(path).context(|| format!("creating {path}"))?;
    serde_json::to_writer(&mut file, data).context(|| format!("writing {path}"))?;
    file.write_all(b"\n")?;
    Ok(())
}

fn copy_new(input: File, target: &str, max: u64) -> Result<u64> {
    let expected = input.metadata()?.len();
    let mut output = platform::create_private_file(target)?;
    let copied = io::copy(&mut input.take(max + 1), &mut output)?;
    if copied != expected || copied == 0 || copied > max {
        return Err(Error::new("processing output changed size or exceeded the size limit"));
    }
    output.sync_all()?;
    Ok(copied)
}

fn load_frames(path: &Path, output: &str) -> Result<Vec<Frame>> {
    let root = Directory::open(path)?;
    let mut frames = Vec::new();
    for entry in fs::read_dir(path)? {
        let entry = entry?;
        let Some(filename) = entry.file_name().into_string().ok() else {
            continue;
        };
        let Some(number) = filename
            .strip_prefix("frame_")
            .and_then(|name| name.strip_suffix(".jpg"))
        else {
            continue;
        };
        let index = number
            .parse::<u64>()
            .ok()
            .filter(|number| (1..=MAX_FRAMES as u64).contains(number))
            .ok_or_else(|| Error::new(format!("invalid frame name {filename}")))?;
        if filename != format!("frame_{index:04}.jpg") || frames.len() == MAX_FRAMES {
            return Err(Error::new(format!("invalid frame name {filename} or too many frames")));
        }
        let input = root.trusted_input(&RelativePath::new(&filename)?, MAX_FRAME)?;
        let target = join(output, &filename);
        copy_new(input, &target, MAX_FRAME)?;
        frames.push(Frame {
            timestamp_ms: (index - 1) * 60_000,
            path: target,
        });
    }
    frames.sort_by_key(|frame| frame.timestamp_ms);
    Ok(frames)
}

fn log_claude_result(logs: &str, completed: &platform::Completed, elapsed: Duration) -> Result<()> {
    let result: Option<Value> = completed.stderr.split(|byte| *byte == b'\n').rev().find_map(|line| {
        let result: Value = serde_json::from_slice(line).ok()?;
        result["subtype"].is_string().then_some(result)
    });
    let Some(result) = result else { return Ok(()) };
    fs::write(join(logs, "stage2-result.json"), files::to_json(&result, 1))?;
    let summary = json!({
        "wall_sec": elapsed.as_secs(),
        "exit": completed.code,
        "cost_usd": result["total_cost_usd"],
        "turns": result["num_turns"],
        "denials": result["permission_denials"],
        "usage": result["usage"]
    });
    fs::write(join(logs, "stage2-summary.json"), files::to_json(&summary, 1))?;
    log::info(format!(
        "Claude: {} USD, {} turns in {} s",
        summary["cost_usd"],
        summary["turns"],
        elapsed.as_secs()
    ));
    Ok(())
}

#[cfg(windows)]
fn log_windows_claude_result(logs: &str, result: &Value, exit: i32, elapsed: Duration) -> Result<()> {
    fs::write(join(logs, "stage2-result.json"), files::to_json(result, 1))?;
    let summary = json!({
        "wall_sec": elapsed.as_secs(),
        "exit": exit,
        "cost_usd": result["total_cost_usd"],
        "turns": result["num_turns"],
        "denials": result["permission_denials"],
        "usage": result["usage"]
    });
    fs::write(join(logs, "stage2-summary.json"), files::to_json(&summary, 1))?;
    log::info(format!(
        "Claude: {} USD, {} turns in {} s",
        summary["cost_usd"],
        summary["turns"],
        elapsed.as_secs()
    ));
    Ok(())
}

fn meeting<'a>(recording: &'a str, probe: &'a Value) -> Result<Meeting<'a>> {
    let info = &probe["meeting_assistant"];
    let duration = probe["duration_sec"]
        .as_f64()
        .filter(|duration| (0.0..=u32::MAX as f64).contains(duration))
        .ok_or_else(|| Error::new("recording has an invalid duration"))?;
    let duration_ms = (duration * 1000.0).round() as u64;
    let duration_i64 = i64::try_from(duration_ms).map_err(|_| Error::new("recording has an invalid duration"))?;
    let start = match info["started_at"].as_str().and_then(parse_timestamp) {
        Some(start) => start,
        None => {
            let start = decide::recording_start(recording).ok_or_else(|| Error::new("recording has no start time"))?;
            platform::local_epoch(start)?.saturating_mul(1000)
        }
    };
    let end = start
        .checked_add(duration_i64)
        .ok_or_else(|| Error::new("recording end time is out of range"))?;
    Ok(Meeting {
        id: recording.strip_suffix(".mp4").unwrap_or(recording),
        title: info["page_title"].as_str().filter(|title| !title.trim().is_empty()),
        application: info["app"].as_str().filter(|app| !app.trim().is_empty()),
        started_at: timestamp(start)?,
        ended_at: timestamp(end)?,
        duration_ms,
        recording_filename: recording,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_files_script_timeout_allows_a_long_upload() {
        assert_eq!(FILES_TIMEOUT, Duration::from_secs(90 * 60));
    }

    fn files_plan_for_uploaded(url: &str) -> Result<(FilesPlan, Vec<String>)> {
        let dir = std::env::temp_dir().join(files::unique_name("mmr-files-url-test-"));
        fs::create_dir_all(&dir).unwrap();
        let root = dir.to_string_lossy().into_owned();
        let recordings = join(&root, "recordings");
        fs::create_dir_all(&recordings).unwrap();
        let mut config = config::Config::new(
            Some(recordings.clone()),
            "A".into(),
            "2026-11-25T00:00:00".into(),
            "/usr/bin/true".into(),
            "/usr/bin/python3".into(),
        );
        config.jobs_dir = join(&root, "jobs");
        let system = HostSystem::new(config, recordings.clone()).unwrap();
        let entry = Entry {
            files: Some(crate::state::FilesWork {
                recordings_root: recordings,
                attempts: 0,
                uploaded_urls: Vec::new(),
                phase: crate::state::FilesPhase::Script,
            }),
            ..Entry::new(crate::state::Status::Done, 3, 2.5, json!({}))
        };
        let response = FilesResponse {
            actions: vec![FilesAction::Uploaded { url: url.to_string() }],
        };
        let result = system.build_files_plan("rec.mp4", &entry, &"a".repeat(64), false, response);
        let _ = fs::remove_dir_all(&dir);
        result
    }

    #[test]
    fn an_uploaded_url_with_a_newline_is_refused() {
        let error = files_plan_for_uploaded("https://example.invalid/a\nb").unwrap_err();
        assert_eq!(error.to_string(), "uploaded URL must not contain control characters");
    }

    #[test]
    fn an_uploaded_url_with_a_carriage_return_is_refused() {
        let error = files_plan_for_uploaded("https://example.invalid/a\rb").unwrap_err();
        assert_eq!(error.to_string(), "uploaded URL must not contain control characters");
    }

    #[test]
    fn an_uploaded_url_with_a_nul_is_refused() {
        let error = files_plan_for_uploaded("https://example.invalid/a\0b").unwrap_err();
        assert_eq!(error.to_string(), "uploaded URL must not contain control characters");
    }

    #[test]
    fn an_overlong_uploaded_url_is_refused() {
        let url = format!(
            "https://example.invalid/{}",
            "a".repeat(2049 - "https://example.invalid/".len())
        );
        assert_eq!(url.len(), 2049);
        let error = files_plan_for_uploaded(&url).unwrap_err();
        assert_eq!(error.to_string(), "uploaded URL must be at most 2048 bytes");
    }

    #[test]
    fn a_normal_https_uploaded_url_passes() {
        let url = "https://example.invalid/upload/fixture-meeting";
        let (plan, uploaded) = files_plan_for_uploaded(url).unwrap();
        assert!(plan.actions.is_empty());
        assert_eq!(uploaded, [url]);
    }

    #[test]
    fn a_place_below_a_parent_of_the_recordings_folder_is_the_original() {
        #[cfg(windows)]
        let (recordings_root, parent_root, recording) = (r"C:\Meetings\recordings", r"C:\Meetings", "rec.mp4");
        #[cfg(not(windows))]
        let (recordings_root, parent_root, recording) = ("/meetings/recordings", "/meetings", "rec.mp4");
        let parent_path = format!("recordings/{recording}");
        assert!(place_replaces_original(
            parent_root,
            &parent_path,
            recordings_root,
            recording
        ));
        assert!(!place_replaces_original(
            parent_root,
            "other/recordings/rec.mp4",
            recordings_root,
            recording
        ));
        assert!(!place_replaces_original(
            parent_root,
            "recordings/other.mp4",
            recordings_root,
            recording
        ));
        #[cfg(any(target_os = "macos", windows))]
        assert!(place_replaces_original(
            &parent_root.to_uppercase(),
            &parent_path.to_uppercase(),
            recordings_root,
            recording
        ));
    }
}
