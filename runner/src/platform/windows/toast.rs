//! Windows toast notifications through PowerShell and the WinRT toast classes.

use std::os::windows::process::CommandExt;
use std::process::{Command, Stdio};
use std::time::Duration;

use windows_sys::Win32::System::Threading::CREATE_NO_WINDOW;

use crate::log;

pub const TITLE_ENV: &str = "MMR_TOAST_TITLE";
pub const TEXT_ENV: &str = "MMR_TOAST_TEXT";
pub const NOTIFY_TIMEOUT: Duration = Duration::from_secs(5);

/// PowerShell's own application user model ID, which Windows shows as the sender of the toast.
pub const APP_ID: &str = r"{1AC14E77-02E7-4E5D-B744-2EB1AE5198B7}\WindowsPowerShell\v1.0\powershell.exe";

/// The command is a constant script, with the application ID filled in from the constant above. Title and text
/// reach it only through the environment, so characters in a recording's name can never become part of the
/// command.
const SCRIPT: &str = r#"
$null = [Windows.UI.Notifications.ToastNotificationManager, Windows.UI.Notifications, ContentType = WindowsRuntime]
$null = [Windows.Data.Xml.Dom.XmlDocument, Windows.Data.Xml.Dom.XmlDocument, ContentType = WindowsRuntime]
$template = [Windows.UI.Notifications.ToastNotificationManager]::GetTemplateContent([Windows.UI.Notifications.ToastTemplateType]::ToastText02)
$texts = $template.GetElementsByTagName('text')
$null = $texts.Item(0).AppendChild($template.CreateTextNode($env:MMR_TOAST_TITLE))
$null = $texts.Item(1).AppendChild($template.CreateTextNode($env:MMR_TOAST_TEXT))
$toast = [Windows.UI.Notifications.ToastNotification]::new($template)
[Windows.UI.Notifications.ToastNotificationManager]::CreateToastNotifier('__TOAST_APP_ID__').Show($toast)
"#;

pub fn command(title: &str, message: &str) -> Command {
    let script = SCRIPT.replace("__TOAST_APP_ID__", APP_ID);
    let mut command = Command::new("powershell.exe");
    command
        .args([
            "-NoProfile",
            "-NonInteractive",
            "-WindowStyle",
            "Hidden",
            "-Command",
            &script,
        ])
        .env(TITLE_ENV, title)
        .env(TEXT_ENV, message)
        .env("NoDefaultCurrentDirectoryInExePath", "1")
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::piped())
        .creation_flags(CREATE_NO_WINDOW);
    command
}

pub fn notify(title: &str, message: &str) {
    let command = command(title, message);
    match super::process::run(command, &[], NOTIFY_TIMEOUT, &|| false, false) {
        Ok(Some(completed)) if completed.code == 0 => {}
        Ok(Some(completed)) => log::warn(format!(
            "could not notify: powershell.exe exited with {}: {}",
            completed.code,
            String::from_utf8_lossy(&completed.stderr).trim()
        )),
        Ok(None) => {}
        Err(error) => log::warn(format!("could not notify: {error}")),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn args(command: &Command) -> String {
        command
            .get_args()
            .map(|arg| arg.to_string_lossy().into_owned())
            .collect::<Vec<_>>()
            .join(" ")
    }

    #[test]
    fn the_command_uses_the_winrt_toast_classes_and_powershell_application_id() {
        let command = command("Transcript ready", "recording.mp4 -> transcript.json");
        assert_eq!(command.get_program(), "powershell.exe");
        let text = args(&command);
        assert!(
            text.contains("Windows.UI.Notifications.ToastNotificationManager"),
            "{text}"
        );
        assert!(text.contains("Windows.Data.Xml.Dom.XmlDocument"), "{text}");
        assert!(text.contains("CreateToastNotifier"), "{text}");
        assert!(text.contains(APP_ID), "{text}");
        assert!(text.contains("CreateTextNode"), "{text}");
        assert!(command.get_args().any(|arg| arg == "-WindowStyle"));
    }

    #[test]
    fn quotes_newlines_and_subexpressions_stay_out_of_the_command_text() {
        let title = "Transcript \"ready\" $(calc.exe) 'quoted'";
        let message = "line one\nline two $(Start-Process calc) \\\" ; Remove-Item x";
        let plain = args(&command("title", "text"));
        let command = command(title, message);
        let text = args(&command);
        assert_eq!(text, plain, "the values changed the command text");
        assert!(!text.contains("calc"), "{text}");
        assert!(!text.contains("Transcript"), "{text}");
        assert!(!text.contains("line one"), "{text}");
        assert!(!text.contains("$("), "{text}");
        let mut title_value = None;
        let mut text_value = None;
        for (key, value) in command.get_envs() {
            let value = value.map(|value| value.to_string_lossy().into_owned());
            if key == TITLE_ENV {
                title_value = value.clone();
            }
            if key == TEXT_ENV {
                text_value = value;
            }
        }
        assert_eq!(title_value.as_deref(), Some(title));
        assert_eq!(text_value.as_deref(), Some(message));
    }
}
