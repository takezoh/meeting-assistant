//! The offline self-check pass record for one installation and machine.
//!
//! Setup writes the record after the offline AppContainer self-check and the runtime validation pass.
//! Replacement scripts and Windows generation are refused unless a matching pass record is present.

use std::ffi::OsStr;
use std::fs;
use std::io;
use std::os::windows::ffi::OsStrExt;
use std::ptr;

use serde::{Deserialize, Serialize};
use windows_sys::Win32::System::Registry::{
    HKEY, HKEY_LOCAL_MACHINE, KEY_READ, REG_DWORD, REG_SZ, REG_VALUE_TYPE, RegCloseKey, RegOpenKeyExW, RegQueryValueExW,
};

use crate::error::{Context, Error, Result};
use crate::files;
use crate::stages::join;

pub const RECORD_FILE: &str = "self-check.json";
pub const FAILURE_FILE: &str = "self-check-failure.txt";

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SelfCheckRecord {
    pub passed: bool,
    pub runner_version: String,
    pub windows_build: String,
}

impl SelfCheckRecord {
    /// A passed record for this runner version and Windows build.
    pub fn current_pass() -> Result<Self> {
        Ok(Self {
            passed: true,
            runner_version: env!("CARGO_PKG_VERSION").to_string(),
            windows_build: current_windows_build()?,
        })
    }
}

pub fn record_path(support_dir: &str) -> String {
    join(support_dir, RECORD_FILE)
}

pub fn failure_path(support_dir: &str) -> String {
    join(support_dir, FAILURE_FILE)
}

fn wide(text: &str) -> Result<Vec<u16>> {
    if text.contains('\0') {
        return Err(Error::new("registry names cannot contain a NUL character"));
    }
    Ok(OsStr::new(text).encode_wide().chain(std::iter::once(0)).collect())
}

fn registry_value(key: HKEY, name: &str) -> Result<Option<(REG_VALUE_TYPE, Vec<u8>)>> {
    let name = wide(name)?;
    let mut kind: REG_VALUE_TYPE = 0;
    let mut size: u32 = 0;
    // SAFETY: `key` is open and the pointers are valid for the size query.
    let status = unsafe { RegQueryValueExW(key, name.as_ptr(), ptr::null(), &mut kind, ptr::null_mut(), &mut size) };
    if status == windows_sys::Win32::Foundation::ERROR_FILE_NOT_FOUND {
        return Ok(None);
    }
    if status != 0 {
        return Err(Error::new(format!(
            "reading the Windows build value: {}",
            io::Error::from_raw_os_error(status as i32)
        )));
    }
    let mut bytes = vec![0u8; size as usize];
    // SAFETY: `bytes` has room for `size` bytes and `key` is open.
    let status = unsafe {
        RegQueryValueExW(
            key,
            name.as_ptr(),
            ptr::null(),
            &mut kind,
            bytes.as_mut_ptr(),
            &mut size,
        )
    };
    if status != 0 {
        return Err(Error::new(format!(
            "reading the Windows build value: {}",
            io::Error::from_raw_os_error(status as i32)
        )));
    }
    bytes.truncate(size as usize);
    Ok(Some((kind, bytes)))
}

fn registry_dword(key: HKEY, name: &str) -> Result<Option<u32>> {
    let Some((kind, bytes)) = registry_value(key, name)? else {
        return Ok(None);
    };
    if kind != REG_DWORD || bytes.len() != 4 {
        return Err(Error::new(format!("the Windows build value {name} is not a DWORD")));
    }
    Ok(Some(u32::from_le_bytes([bytes[0], bytes[1], bytes[2], bytes[3]])))
}

fn registry_string(key: HKEY, name: &str) -> Result<Option<String>> {
    let Some((kind, bytes)) = registry_value(key, name)? else {
        return Ok(None);
    };
    if kind != REG_SZ && kind != windows_sys::Win32::System::Registry::REG_EXPAND_SZ {
        return Err(Error::new(format!("the Windows build value {name} is not a string")));
    }
    let mut units: Vec<u16> = bytes
        .as_chunks::<2>()
        .0
        .iter()
        .map(|pair| u16::from_le_bytes(*pair))
        .collect();
    while units.last() == Some(&0) {
        units.pop();
    }
    Ok(Some(String::from_utf16_lossy(&units)))
}

/// The Windows build keyed by major, minor and build number (not the UBR).
pub fn current_windows_build() -> Result<String> {
    let path = wide(r"SOFTWARE\Microsoft\Windows NT\CurrentVersion")?;
    let mut key: HKEY = ptr::null_mut();
    // SAFETY: `path` is NUL-terminated and `key` is a valid destination.
    let status = unsafe { RegOpenKeyExW(HKEY_LOCAL_MACHINE, path.as_ptr(), 0, KEY_READ, &mut key) };
    if status != 0 {
        return Err(Error::new(format!(
            "reading the Windows build: {}",
            io::Error::from_raw_os_error(status as i32)
        )));
    }
    let result = (|| {
        let major = registry_dword(key, "CurrentMajorVersionNumber")?
            .ok_or_else(|| Error::new("the Windows build has no major version number"))?;
        let minor = registry_dword(key, "CurrentMinorVersionNumber")?.unwrap_or(0);
        let build_text = registry_string(key, "CurrentBuildNumber")?
            .ok_or_else(|| Error::new("the Windows build has no build number"))?;
        let digits: String = build_text.trim().chars().take_while(char::is_ascii_digit).collect();
        let build: u32 = digits
            .parse()
            .map_err(|_| Error::new(format!("the Windows build number {build_text:?} is not numeric")))?;
        Ok(format!("{major}.{minor}.{build}"))
    })();
    // SAFETY: the key handle was opened above and is closed once.
    unsafe { RegCloseKey(key) };
    result
}

pub fn write_record(support_dir: &str, record: &SelfCheckRecord) -> Result<()> {
    let path = record_path(support_dir);
    files::write_atomically(&path, &(files::to_json(record, 2) + "\n"))?;
    if record.passed {
        let _ = fs::remove_file(failure_path(support_dir));
    }
    Ok(())
}

/// Records a failed runtime self-check with this runner version and Windows build, plus why it failed.
pub fn write_failure_record(support_dir: &str, reason: &str) -> Result<()> {
    let record = SelfCheckRecord {
        passed: false,
        runner_version: env!("CARGO_PKG_VERSION").to_string(),
        windows_build: current_windows_build()?,
    };
    files::write_atomically(&record_path(support_dir), &(files::to_json(&record, 2) + "\n"))?;
    files::write_atomically(&failure_path(support_dir), &format!("{reason}\n"))
}

/// The recorded failure reason when it belongs to this runner version and Windows build.
pub fn current_failure(support_dir: &str) -> Result<Option<String>> {
    let path = record_path(support_dir);
    let text = match fs::read_to_string(&path) {
        Ok(text) => text,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(None),
        Err(error) => return Err(error).context(|| format!("reading the self-check record {path}")),
    };
    let Ok(record) = serde_json::from_str::<SelfCheckRecord>(&text) else {
        return Ok(None);
    };
    if record.passed
        || record.runner_version != env!("CARGO_PKG_VERSION")
        || record.windows_build != current_windows_build()?
    {
        return Ok(None);
    }
    let reason = match fs::read_to_string(failure_path(support_dir)) {
        Ok(text) if !text.trim().is_empty() => text.trim().to_string(),
        _ => "the offline self-check failed; run setup to check it again".to_string(),
    };
    Ok(Some(reason))
}

/// Refuses unless a passed record for this runner version and Windows build is present.
pub fn require_passed(support_dir: &str) -> Result<()> {
    let path = record_path(support_dir);
    let text = match fs::read_to_string(&path) {
        Ok(text) => text,
        Err(error) if error.kind() == io::ErrorKind::NotFound => {
            return Err(Error::new(format!(
                "the offline self-check pass record is missing at {path}; run setup"
            )));
        }
        Err(error) => return Err(error).context(|| format!("reading the self-check pass record {path}")),
    };
    let record: SelfCheckRecord =
        serde_json::from_str(&text).context(|| format!("reading the self-check pass record {path}"))?;
    if !record.passed {
        return Err(Error::new(format!(
            "the offline self-check pass record at {path} does not record a pass"
        )));
    }
    let version = env!("CARGO_PKG_VERSION");
    if record.runner_version != version {
        return Err(Error::new(format!(
            "the offline self-check pass record at {path} is for runner version {}, not {version}; run setup",
            record.runner_version
        )));
    }
    let build = current_windows_build()?;
    if record.windows_build != build {
        return Err(Error::new(format!(
            "the offline self-check pass record at {path} is for Windows build {}, not {build}; run setup",
            record.windows_build
        )));
    }
    Ok(())
}
