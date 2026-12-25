//! The logon entry for the watcher loop, under `HKCU\Software\Microsoft\Windows\CurrentVersion\Run`.
//!
//! The functions that touch a key take the root key as a parameter, so tests can work against a private hive
//! loaded from a temporary file with `RegLoadAppKeyW` instead of the person's registry.

use std::ffi::OsStr;
use std::io;
use std::os::windows::ffi::OsStrExt;
use std::ptr;

use windows_sys::Win32::Foundation::{ERROR_FILE_NOT_FOUND, ERROR_SUCCESS};
use windows_sys::Win32::System::Registry::{
    HKEY, HKEY_CURRENT_USER, KEY_QUERY_VALUE, KEY_SET_VALUE, KEY_WRITE, REG_DWORD, REG_OPTION_NON_VOLATILE, REG_SZ,
    REG_VALUE_TYPE, RegCloseKey, RegCreateKeyExW, RegDeleteValueW, RegFlushKey, RegOpenKeyExW, RegQueryValueExW,
    RegSetValueExW,
};

#[cfg(test)]
use windows_sys::Win32::System::Registry::{KEY_ALL_ACCESS, RegLoadAppKeyW};

use crate::error::{Context, Error, Result};

pub const RUN_KEY: &str = r"Software\Microsoft\Windows\CurrentVersion\Run";
pub const RUN_VALUE: &str = "MeetingMinutesRunner";

fn wide(text: &str) -> Result<Vec<u16>> {
    if text.contains('\0') {
        return Err(Error::new("registry names and values cannot contain a NUL character"));
    }
    Ok(OsStr::new(text).encode_wide().chain(std::iter::once(0)).collect())
}

fn check(status: u32, what: &str) -> Result<()> {
    if status == ERROR_SUCCESS {
        Ok(())
    } else {
        Err(Error::new(format!(
            "{what}: {}",
            io::Error::from_raw_os_error(status as i32)
        )))
    }
}

struct Key(HKEY);

impl Drop for Key {
    fn drop(&mut self) {
        // SAFETY: the handle was returned by an open/create call and is closed once.
        unsafe { RegCloseKey(self.0) };
    }
}

/// A registry hive loaded from a file as an application hive, used only by tests.
#[cfg(test)]
struct Hive(HKEY);

#[cfg(test)]
impl Hive {
    fn load(path: &str) -> Result<Hive> {
        let path = wide(path)?;
        let mut key: HKEY = ptr::null_mut();
        // SAFETY: `path` is a NUL-terminated UTF-16 string and `key` is a valid destination.
        let status = unsafe { RegLoadAppKeyW(path.as_ptr(), &mut key, KEY_ALL_ACCESS, 0, 0) };
        check(status, "loading a private registry hive")?;
        Ok(Hive(key))
    }

    fn raw(&self) -> HKEY {
        self.0
    }
}

#[cfg(test)]
impl Drop for Hive {
    fn drop(&mut self) {
        // SAFETY: the hive handle was returned by RegLoadAppKeyW and is closed once.
        unsafe { RegCloseKey(self.0) };
    }
}

fn open(root: HKEY, key: &str, access: u32) -> Result<Option<Key>> {
    let key = wide(key)?;
    let mut handle: HKEY = ptr::null_mut();
    // SAFETY: `key` is NUL-terminated and `handle` is a valid destination.
    let status = unsafe { RegOpenKeyExW(root, key.as_ptr(), 0, access, &mut handle) };
    if status == ERROR_FILE_NOT_FOUND {
        return Ok(None);
    }
    check(status, "opening the registry key")?;
    Ok(Some(Key(handle)))
}

/// Reads a string value below `root`. A missing key or value is `Ok(None)`.
fn read(root: HKEY, key: &str, name: &str) -> Result<Option<String>> {
    let Some(key) = open(root, key, KEY_QUERY_VALUE)? else {
        return Ok(None);
    };
    let name = wide(name)?;
    let mut kind: REG_VALUE_TYPE = 0;
    let mut size: u32 = 0;
    // SAFETY: the handle is open and the pointers are valid for this size query.
    let status = unsafe { RegQueryValueExW(key.0, name.as_ptr(), ptr::null(), &mut kind, ptr::null_mut(), &mut size) };
    if status == ERROR_FILE_NOT_FOUND {
        return Ok(None);
    }
    check(status, "reading the registry value")?;
    if kind != REG_SZ && kind != windows_sys::Win32::System::Registry::REG_EXPAND_SZ {
        return Err(Error::new(format!(
            "registry value {name:?} is not a string (type {kind})"
        )));
    }
    let mut bytes = vec![0u8; size as usize];
    // SAFETY: `bytes` has room for `size` bytes and the handle is open.
    let status = unsafe {
        RegQueryValueExW(
            key.0,
            name.as_ptr(),
            ptr::null(),
            &mut kind,
            bytes.as_mut_ptr(),
            &mut size,
        )
    };
    check(status, "reading the registry value")?;
    let mut units: Vec<u16> = bytes[..size as usize]
        .as_chunks::<2>()
        .0
        .iter()
        .map(|pair| u16::from_le_bytes(*pair))
        .collect();
    while units.last() == Some(&0) {
        units.pop();
    }
    String::from_utf16(&units)
        .map(Some)
        .context(|| "decoding the registry value".into())
}

/// Reads a DWORD value below `root`. A missing key or value is `Ok(None)`; a value of another type or size is
/// an error so that callers do not mistake a malformed policy for its default.
pub(crate) fn read_dword(root: HKEY, key: &str, name: &str) -> Result<Option<u32>> {
    let Some(key) = open(root, key, KEY_QUERY_VALUE)? else {
        return Ok(None);
    };
    let wide_name = wide(name)?;
    let mut kind: REG_VALUE_TYPE = 0;
    let mut size: u32 = 0;
    // SAFETY: the handle is open and the pointers are valid for this size query.
    let status = unsafe {
        RegQueryValueExW(
            key.0,
            wide_name.as_ptr(),
            ptr::null(),
            &mut kind,
            ptr::null_mut(),
            &mut size,
        )
    };
    if status == ERROR_FILE_NOT_FOUND {
        return Ok(None);
    }
    check(status, "reading the registry value")?;
    if kind != REG_DWORD || size != 4 {
        return Err(Error::new(format!(
            "registry value {name:?} is not a DWORD (type {kind}, {size} bytes)"
        )));
    }
    let mut value: u32 = 0;
    let mut read_size: u32 = 4;
    // SAFETY: `value` has room for one DWORD and the handle is open.
    let status = unsafe {
        RegQueryValueExW(
            key.0,
            wide_name.as_ptr(),
            ptr::null(),
            &mut kind,
            &mut value as *mut u32 as *mut u8,
            &mut read_size,
        )
    };
    check(status, "reading the registry value")?;
    if kind != REG_DWORD || read_size != 4 {
        return Err(Error::new(format!(
            "registry value {name:?} changed while it was being read"
        )));
    }
    Ok(Some(value))
}

/// Writes a string value below `root`, creating the key and its missing parents.
fn write(root: HKEY, key: &str, name: &str, value: &str) -> Result<()> {
    let key = wide(key)?;
    let name = wide(name)?;
    if value.contains('\0') {
        return Err(Error::new("registry values cannot contain a NUL character"));
    }
    let units: Vec<u16> = OsStr::new(value).encode_wide().chain(std::iter::once(0)).collect();
    let mut handle: HKEY = ptr::null_mut();
    // SAFETY: `key` is NUL-terminated and `handle` is a valid destination; the other pointers are null.
    let status = unsafe {
        RegCreateKeyExW(
            root,
            key.as_ptr(),
            0,
            ptr::null(),
            REG_OPTION_NON_VOLATILE,
            KEY_WRITE,
            ptr::null(),
            &mut handle,
            ptr::null_mut(),
        )
    };
    check(status, "creating the registry key")?;
    let key = Key(handle);
    let bytes = units.len() * 2;
    let bytes = u32::try_from(bytes).map_err(|_| Error::new("registry value is too long"))?;
    // SAFETY: `units` is a NUL-terminated UTF-16 string with `bytes` bytes and the handle is open.
    let status = unsafe { RegSetValueExW(key.0, name.as_ptr(), 0, REG_SZ, units.as_ptr() as *const u8, bytes) };
    check(status, "writing the registry value")?;
    // SAFETY: the handle is open for writing.
    let status = unsafe { RegFlushKey(key.0) };
    check(status, "flushing the registry key")
}

/// Deletes a string value below `root`; false when the key or value was not there.
fn delete(root: HKEY, key: &str, name: &str) -> Result<bool> {
    let Some(key) = open(root, key, KEY_SET_VALUE)? else {
        return Ok(false);
    };
    let name = wide(name)?;
    // SAFETY: the handle is open for deleting values and `name` is NUL-terminated.
    let status = unsafe { RegDeleteValueW(key.0, name.as_ptr()) };
    if status == ERROR_FILE_NOT_FOUND {
        return Ok(false);
    }
    check(status, "deleting the registry value")?;
    // SAFETY: the handle is open.
    let status = unsafe { RegFlushKey(key.0) };
    check(status, "flushing the registry key")?;
    Ok(true)
}

/// Quotes a program path for a `Run` command line, where a path without quotes would be split at spaces.
pub fn quoted_command(program: &str) -> String {
    format!("\"{program}\"")
}

fn names_program(value: &str, program: &str) -> bool {
    value.eq_ignore_ascii_case(&quoted_command(program)) || value.eq_ignore_ascii_case(program)
}

#[derive(Debug, PartialEq, Eq)]
pub enum Removal {
    Absent,
    Removed,
    Other,
}

fn registered_at(root: HKEY, key: &str, name: &str, program: &str) -> Result<bool> {
    let Some(value) = read(root, key, name)? else {
        return Ok(false);
    };
    Ok(names_program(&value, program))
}

fn remove_if_ours(root: HKEY, key: &str, name: &str, program: &str) -> Result<Removal> {
    let Some(value) = read(root, key, name)? else {
        return Ok(Removal::Absent);
    };
    if !names_program(&value, program) {
        return Ok(Removal::Other);
    }
    if delete(root, key, name)? {
        Ok(Removal::Removed)
    } else {
        Ok(Removal::Absent)
    }
}

/// Whether the logon entry names `program`.
pub fn is_registered(program: &str) -> Result<bool> {
    registered_at(HKEY_CURRENT_USER, RUN_KEY, RUN_VALUE, program)
}

pub fn register(program: &str) -> Result<()> {
    write(HKEY_CURRENT_USER, RUN_KEY, RUN_VALUE, &quoted_command(program))
}

/// Removes the logon entry only when it names `program`; another program's value is left alone.
pub fn unregister(program: &str) -> Result<Removal> {
    remove_if_ours(HKEY_CURRENT_USER, RUN_KEY, RUN_VALUE, program)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;
    use std::path::PathBuf;
    use std::sync::atomic::{AtomicU32, Ordering};
    use std::time::{SystemTime, UNIX_EPOCH};

    static COUNTER: AtomicU32 = AtomicU32::new(0);

    struct TempFile(PathBuf);

    impl TempFile {
        fn new() -> TempFile {
            let count = COUNTER.fetch_add(1, Ordering::Relaxed);
            let nanos = SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .unwrap_or_default()
                .as_nanos();
            let dir = std::env::temp_dir().join(format!("mmr-registry-test-{}-{nanos}-{count}", std::process::id()));
            fs::create_dir_all(&dir).unwrap();
            TempFile(dir.join("private.hive"))
        }
    }

    impl Drop for TempFile {
        fn drop(&mut self) {
            if let Some(dir) = self.0.parent() {
                let _ = fs::remove_dir_all(dir);
            }
        }
    }

    #[test]
    fn a_value_can_be_written_read_overwritten_and_deleted_in_a_private_hive() {
        let file = TempFile::new();
        let path = file.0.to_string_lossy().into_owned();
        let hive = Hive::load(&path).unwrap();
        let root = hive.raw();

        assert_eq!(read(root, RUN_KEY, RUN_VALUE).unwrap(), None);
        assert!(!delete(root, RUN_KEY, RUN_VALUE).unwrap());

        let first = quoted_command(r"C:\Users\A B\日本語 会議\meeting-minutes-runner-watch.exe");
        write(root, RUN_KEY, RUN_VALUE, &first).unwrap();
        assert_eq!(read(root, RUN_KEY, RUN_VALUE).unwrap(), Some(first.clone()));

        let second = quoted_command(r"C:\Users\C D\別のフォルダー\meeting-minutes-runner-watch.exe");
        write(root, RUN_KEY, RUN_VALUE, &second).unwrap();
        assert_eq!(read(root, RUN_KEY, RUN_VALUE).unwrap(), Some(second));

        assert!(delete(root, RUN_KEY, RUN_VALUE).unwrap());
        assert_eq!(read(root, RUN_KEY, RUN_VALUE).unwrap(), None);
        assert!(!delete(root, RUN_KEY, RUN_VALUE).unwrap());
    }

    #[test]
    fn a_missing_key_reads_as_absent_and_deletes_nothing() {
        let file = TempFile::new();
        let path = file.0.to_string_lossy().into_owned();
        let hive = Hive::load(&path).unwrap();
        let root = hive.raw();
        let missing = r"Software\NotThere\Run";
        assert_eq!(read(root, missing, RUN_VALUE).unwrap(), None);
        assert!(!delete(root, missing, RUN_VALUE).unwrap());
    }

    #[test]
    fn the_value_survives_closing_and_reloading_the_hive() {
        let file = TempFile::new();
        let path = file.0.to_string_lossy().into_owned();
        let value = quoted_command(r"C:\Users\A B\日本語\watch.exe");
        {
            let hive = Hive::load(&path).unwrap();
            write(hive.raw(), RUN_KEY, RUN_VALUE, &value).unwrap();
        }
        let hive = Hive::load(&path).unwrap();
        assert_eq!(read(hive.raw(), RUN_KEY, RUN_VALUE).unwrap(), Some(value));
    }

    #[test]
    fn a_path_with_spaces_and_japanese_text_is_quoted_for_the_run_key() {
        assert_eq!(
            quoted_command(r"C:\Users\A B\日本語 会議\meeting-minutes-runner-watch.exe"),
            r#""C:\Users\A B\日本語 会議\meeting-minutes-runner-watch.exe""#
        );
    }

    #[test]
    fn only_a_value_naming_the_same_program_is_removed() {
        let file = TempFile::new();
        let path = file.0.to_string_lossy().into_owned();
        let hive = Hive::load(&path).unwrap();
        let root = hive.raw();
        let ours = r"C:\Users\A B\日本語\MeetingMinutesRunner\bin\meeting-minutes-runner-watch.exe";
        let other = r"C:\Other\meeting-minutes-runner-watch.exe";

        write(root, RUN_KEY, RUN_VALUE, &quoted_command(other)).unwrap();
        assert!(!registered_at(root, RUN_KEY, RUN_VALUE, ours).unwrap());
        assert_eq!(remove_if_ours(root, RUN_KEY, RUN_VALUE, ours).unwrap(), Removal::Other);
        assert_eq!(read(root, RUN_KEY, RUN_VALUE).unwrap(), Some(quoted_command(other)));
        assert_eq!(
            remove_if_ours(root, RUN_KEY, RUN_VALUE, other).unwrap(),
            Removal::Removed
        );
        assert_eq!(read(root, RUN_KEY, RUN_VALUE).unwrap(), None);
        assert_eq!(remove_if_ours(root, RUN_KEY, RUN_VALUE, ours).unwrap(), Removal::Absent);

        write(root, RUN_KEY, RUN_VALUE, &quoted_command(ours)).unwrap();
        assert!(registered_at(root, RUN_KEY, RUN_VALUE, ours).unwrap());
        assert_eq!(
            remove_if_ours(root, RUN_KEY, RUN_VALUE, ours).unwrap(),
            Removal::Removed
        );
    }
}
