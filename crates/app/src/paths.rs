//! Where recordings are saved and the report another program reads with `--show-paths`.

use std::path::{Path, PathBuf};

use meeting_assistant_core::Config;

/// The folder the app records to.
///
/// This is `output_directory` when the settings name one, otherwise `MeetingAssistant` under the OS videos folder. A
/// relative folder is resolved against the working directory so that the reported path is always absolute.
pub fn recordings_folder(config: &Config, videos_directory: &Path, working_directory: &Path) -> PathBuf {
    let folder = config
        .output_directory
        .clone()
        .unwrap_or_else(|| videos_directory.join("MeetingAssistant"));
    if folder.is_absolute() {
        folder
    } else {
        working_directory.join(folder)
    }
}

/// The one-line JSON report that `--show-paths` prints.
pub fn report_json(recordings: &Path) -> String {
    #[derive(serde::Serialize)]
    struct Report<'a> {
        version: u32,
        recordings: &'a str,
    }

    let recordings = recordings.to_string_lossy();
    serde_json::to_string(&Report {
        version: 1,
        recordings: recordings.as_ref(),
    })
    .expect("a number and a string always serialize to JSON")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn uses_output_directory_when_it_is_set() {
        let root = tempfile::tempdir().unwrap();
        let videos = tempfile::tempdir().unwrap();
        let config = Config {
            output_directory: Some(root.path().join("recordings")),
            ..Config::default()
        };

        assert_eq!(
            recordings_folder(&config, videos.path(), root.path()),
            root.path().join("recordings")
        );
    }

    #[test]
    fn uses_meeting_assistant_under_the_videos_folder_when_unset() {
        let videos = tempfile::tempdir().unwrap();
        let working = tempfile::tempdir().unwrap();

        assert_eq!(
            recordings_folder(&Config::default(), videos.path(), working.path()),
            videos.path().join("MeetingAssistant")
        );
    }

    #[test]
    fn resolves_a_relative_output_directory_against_the_working_directory() {
        let videos = tempfile::tempdir().unwrap();
        let working = tempfile::tempdir().unwrap();
        let config = Config {
            output_directory: Some(PathBuf::from("recordings")),
            ..Config::default()
        };

        assert_eq!(
            recordings_folder(&config, videos.path(), working.path()),
            working.path().join("recordings")
        );
    }

    #[test]
    fn report_has_the_contract_order_and_escapes_the_path() {
        let line = report_json(Path::new("C:\\recordings\\say \"hi\"\\日本"));

        assert!(line.starts_with(r#"{"version":1,"recordings":"#), "{line}");
        let parsed: serde_json::Value = serde_json::from_str(&line).unwrap();
        assert_eq!(parsed["version"], 1);
        assert_eq!(parsed["recordings"], "C:\\recordings\\say \"hi\"\\日本");
    }
}
