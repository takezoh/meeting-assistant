//! Moves an original recording to the Windows Recycle Bin after checking that the bin will keep it.
//!
//! The file is opened through the no-follow [`Directory`], checked and hashed, and the handle is closed
//! before the Shell operation. The volume policy is decided from gathered facts by a pure function; any
//! missing or malformed policy, a volume without a Recycle Bin that keeps files, or any Shell failure is
//! a refusal. The move itself is [`super::recycle`], a rename into the volume's Recycle Bin folder, so a file
//! that cannot go to the Recycle Bin stays where it is. Nothing here calls an erase API or asks the Shell to
//! delete.

use std::ffi::OsString;
use std::io;
use std::mem::{size_of, zeroed};
use std::os::windows::ffi::{OsStrExt, OsStringExt};
use std::path::Path;

use windows_sys::Win32::Storage::FileSystem::{
    GetDriveTypeW, GetVolumeInformationW, GetVolumeNameForVolumeMountPointW, GetVolumePathNameW,
};
use windows_sys::Win32::System::Registry::{HKEY, HKEY_CURRENT_USER, HKEY_LOCAL_MACHINE};
use windows_sys::Win32::UI::Shell::{SHQUERYRBINFO, SHQueryRecycleBinW};

use super::{Directory, mtime, registry};
use crate::platform::TrashResult;
use crate::protocol::RelativePath;
use crate::sha256::sha256_reader;

/// `DRIVE_FIXED` from the Windows SDK; windows-sys gates its module under a feature this backend does not enable.
const DRIVE_FIXED: u32 = 3;
const POLICIES_EXPLORER: &str = r"Software\Microsoft\Windows\CurrentVersion\Policies\Explorer";

#[derive(Debug, Clone, PartialEq, Eq)]
enum DwordValue {
    Missing,
    Dword(u32),
    Malformed(String),
}

/// The gathered facts that decide whether the Recycle Bin would keep the recording rather than erase it.
#[derive(Debug, Clone, PartialEq, Eq)]
struct RecycleFacts {
    file_size: u64,
    drive_type: Option<u32>,
    volume_file_system: Option<String>,
    volume_guid: Option<String>,
    nuke_on_delete: DwordValue,
    max_capacity_mib: DwordValue,
    user_no_recycle_files: DwordValue,
    machine_no_recycle_files: DwordValue,
    recycle_bin_query_ok: bool,
}

/// Decides whether the Recycle Bin on the file's volume would keep the file instead of erasing it.
fn recycle_bin_keeps_file(facts: &RecycleFacts) -> Result<(), String> {
    if facts.drive_type != Some(DRIVE_FIXED) {
        return Err("the recording is not on a fixed local drive".into());
    }
    match facts.volume_file_system.as_deref() {
        Some("NTFS" | "ReFS") => {}
        Some(name) => {
            return Err(format!(
                "the recording's volume uses {name}, whose deletes can bypass the Recycle Bin"
            ));
        }
        None => {
            return Err("the file system of the recording's volume could not be read".into());
        }
    }
    let Some(guid) = facts.volume_guid.as_deref() else {
        return Err("the volume GUID name of the recording could not be read".into());
    };
    if !valid_volume_guid(guid) {
        return Err("the volume GUID name of the recording is malformed".into());
    }
    match &facts.nuke_on_delete {
        DwordValue::Dword(0) => {}
        DwordValue::Dword(_) => {
            return Err("NukeOnDelete is enabled for this volume's Recycle Bin".into());
        }
        DwordValue::Missing => {
            return Err("NukeOnDelete is missing from this volume's Recycle Bin settings".into());
        }
        DwordValue::Malformed(detail) => {
            return Err(format!("NukeOnDelete is malformed: {detail}"));
        }
    }
    let capacity = match &facts.max_capacity_mib {
        DwordValue::Dword(value) => *value,
        DwordValue::Missing => {
            return Err("MaxCapacity is missing from this volume's Recycle Bin settings".into());
        }
        DwordValue::Malformed(detail) => {
            return Err(format!("MaxCapacity is malformed: {detail}"));
        }
    };
    if capacity == 0 {
        return Err("the Recycle Bin capacity for this volume is zero".into());
    }
    let rounded_up_mib = facts.file_size.div_ceil(1024 * 1024);
    if u64::from(capacity) <= rounded_up_mib {
        return Err(format!(
            "the recording needs {rounded_up_mib} MiB, which does not fit in the Recycle Bin capacity of {capacity} MiB"
        ));
    }
    for (label, value) in [
        ("NoRecycleFiles in HKCU", &facts.user_no_recycle_files),
        ("NoRecycleFiles in HKLM", &facts.machine_no_recycle_files),
    ] {
        match value {
            DwordValue::Missing | DwordValue::Dword(0) => {}
            DwordValue::Dword(1) => {
                return Err(format!(
                    "the {label} policy is set to 1, so deletions bypass the Recycle Bin"
                ));
            }
            DwordValue::Dword(other) => {
                return Err(format!("the {label} policy has unexpected value {other}"));
            }
            DwordValue::Malformed(detail) => {
                return Err(format!("the {label} policy is malformed: {detail}"));
            }
        }
    }
    if !facts.recycle_bin_query_ok {
        return Err("the Recycle Bin could not be queried for this volume".into());
    }
    Ok(())
}

/// Moves one original recording to the Recycle Bin after checking the opened file and the volume policy.
pub fn trash_recording(
    root: &str,
    filename: &str,
    expected_size: u64,
    expected_mtime: f64,
    expected_sha256: &str,
    requested_sha256: &str,
) -> TrashResult {
    match move_to_recycle_bin(
        root,
        filename,
        expected_size,
        expected_mtime,
        expected_sha256,
        requested_sha256,
    ) {
        Ok(()) => TrashResult::Trashed,
        Err(reason) => TrashResult::Refused(reason),
    }
}

fn move_to_recycle_bin(
    root: &str,
    filename: &str,
    expected_size: u64,
    expected_mtime: f64,
    expected_sha256: &str,
    requested_sha256: &str,
) -> Result<(), String> {
    let leaf = RelativePath::new(filename).map_err(|error| format!("invalid recording name: {error}"))?;
    if leaf.filename() != filename {
        return Err("expected a single recording filename".into());
    }
    let root_dir =
        Directory::open(Path::new(root)).map_err(|error| format!("opening the recordings folder: {error}"))?;
    let mut file = root_dir
        .trusted_input(&leaf, u64::MAX)
        .map_err(|error| format!("opening the recording: {error}"))?;
    let before = file
        .metadata()
        .map_err(|error| format!("reading the recording: {error}"))?;
    if before.len() != expected_size || mtime(&before) != expected_mtime {
        return Err("the recording does not match its saved size and modification time".into());
    }
    let (digest, count) = sha256_reader(&mut file).map_err(|error| format!("hashing the recording: {error}"))?;
    if count != expected_size {
        return Err("the recording changed size while it was being read".into());
    }
    let after = file
        .metadata()
        .map_err(|error| format!("reading the recording: {error}"))?;
    if after.len() != expected_size || mtime(&after) != expected_mtime {
        return Err("the recording changed while it was being read".into());
    }
    if !digest.eq_ignore_ascii_case(expected_sha256) || !digest.eq_ignore_ascii_case(requested_sha256) {
        return Err("the recording does not match the expected SHA-256".into());
    }
    drop(file);

    let full_path = Path::new(root).join(filename);
    if !full_path.is_absolute() {
        return Err("the recording path is not absolute".into());
    }
    let full_wide = wide_os(full_path.as_os_str()).map_err(|error| format!("encoding the recording path: {error}"))?;
    let volume_path = volume_path_of(&full_wide)?;
    // SAFETY: the volume path is a live NUL-terminated wide string for the call.
    let drive_type = unsafe { GetDriveTypeW(volume_path.as_ptr()) };
    let volume_file_system = file_system_of(&volume_path);
    let volume_guid = volume_guid_of(&volume_path).and_then(|name| parse_volume_guid(&name));
    let (nuke_on_delete, max_capacity_mib) = match &volume_guid {
        Some(guid) => {
            let key = format!(r"Software\Microsoft\Windows\CurrentVersion\Explorer\BitBucket\Volume\{guid}");
            (
                read_registry_dword(HKEY_CURRENT_USER, &key, "NukeOnDelete"),
                read_registry_dword(HKEY_CURRENT_USER, &key, "MaxCapacity"),
            )
        }
        None => (DwordValue::Missing, DwordValue::Missing),
    };
    let user_no_recycle_files = read_registry_dword(HKEY_CURRENT_USER, POLICIES_EXPLORER, "NoRecycleFiles");
    let machine_no_recycle_files = read_registry_dword(HKEY_LOCAL_MACHINE, POLICIES_EXPLORER, "NoRecycleFiles");
    let recycle_bin_query_ok = query_recycle_bin(&volume_path).is_ok();
    let facts = RecycleFacts {
        file_size: expected_size,
        drive_type: Some(drive_type),
        volume_file_system,
        volume_guid,
        nuke_on_delete,
        max_capacity_mib,
        user_no_recycle_files,
        machine_no_recycle_files,
        recycle_bin_query_ok,
    };
    recycle_bin_keeps_file(&facts)?;

    let root_length = volume_path
        .iter()
        .position(|unit| *unit == 0)
        .unwrap_or(volume_path.len());
    let volume_root = Path::new(&OsString::from_wide(&volume_path[..root_length])).to_path_buf();
    super::recycle::move_to_recycle_bin(&full_path, &volume_root, expected_size)
        .map_err(|reason| format!("the recording was kept in its folder: {reason}"))?;
    match std::fs::symlink_metadata(&full_path) {
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(()),
        Ok(_) => Err("the Shell reported the move, but the recording is still in its folder".into()),
        Err(error) => Err(format!(
            "the Shell reported the move, but checking the recording's folder failed: {error}"
        )),
    }
}

pub(super) fn wide_os(text: &std::ffi::OsStr) -> io::Result<Vec<u16>> {
    let mut units: Vec<u16> = text.encode_wide().collect();
    if units.contains(&0) {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "text contains a NUL character",
        ));
    }
    units.push(0);
    Ok(units)
}

fn volume_path_of(full_path: &[u16]) -> Result<Vec<u16>, String> {
    let mut buffer = vec![0u16; 32 * 1024];
    // SAFETY: both pointers are valid for the call and the buffer holds `buffer.len()` UTF-16 units.
    let ok = unsafe { GetVolumePathNameW(full_path.as_ptr(), buffer.as_mut_ptr(), buffer.len() as u32) };
    if ok == 0 {
        return Err(format!(
            "finding the volume of the recording: {}",
            io::Error::last_os_error()
        ));
    }
    let length = buffer.iter().position(|unit| *unit == 0).unwrap_or(buffer.len());
    if length == 0 {
        return Err("finding the volume of the recording returned an empty path".into());
    }
    Ok(buffer[..=length].to_vec())
}

fn file_system_of(volume_path: &[u16]) -> Option<String> {
    let mut buffer = vec![0u16; 256];
    // SAFETY: the volume path is a live NUL-terminated wide string and the name buffer is valid for the call.
    let ok = unsafe {
        GetVolumeInformationW(
            volume_path.as_ptr(),
            std::ptr::null_mut(),
            0,
            std::ptr::null_mut(),
            std::ptr::null_mut(),
            std::ptr::null_mut(),
            buffer.as_mut_ptr(),
            buffer.len() as u32,
        )
    };
    if ok == 0 {
        return None;
    }
    let length = buffer.iter().position(|unit| *unit == 0).unwrap_or(buffer.len());
    if length == 0 {
        return None;
    }
    Some(OsString::from_wide(&buffer[..length]).to_string_lossy().into_owned())
}

fn volume_guid_of(volume_path: &[u16]) -> Option<String> {
    let mut buffer = vec![0u16; 1024];
    // SAFETY: the mount point and output buffer are valid for the call.
    let ok =
        unsafe { GetVolumeNameForVolumeMountPointW(volume_path.as_ptr(), buffer.as_mut_ptr(), buffer.len() as u32) };
    if ok == 0 {
        return None;
    }
    let length = buffer.iter().position(|unit| *unit == 0).unwrap_or(buffer.len());
    Some(OsString::from_wide(&buffer[..length]).to_string_lossy().into_owned())
}

fn parse_volume_guid(volume_name: &str) -> Option<String> {
    let rest = volume_name.strip_prefix(r"\\?\Volume")?.strip_suffix('\\')?;
    valid_volume_guid(rest).then(|| rest.to_string())
}

fn valid_volume_guid(guid: &str) -> bool {
    guid.len() == 38
        && guid.starts_with('{')
        && guid.ends_with('}')
        && guid[1..37]
            .chars()
            .all(|character| character.is_ascii_hexdigit() || character == '-')
}

fn read_registry_dword(root: HKEY, key: &str, name: &str) -> DwordValue {
    match registry::read_dword(root, key, name) {
        Ok(None) => DwordValue::Missing,
        Ok(Some(value)) => DwordValue::Dword(value),
        Err(error) => DwordValue::Malformed(error.to_string()),
    }
}

fn query_recycle_bin(volume_path: &[u16]) -> Result<i64, String> {
    let mut info: SHQUERYRBINFO = unsafe { zeroed() };
    info.cbSize = size_of::<SHQUERYRBINFO>() as u32;
    // SAFETY: the volume path is NUL-terminated and `info` has its `cbSize` set for the call.
    let hr = unsafe { SHQueryRecycleBinW(volume_path.as_ptr(), &mut info) };
    if hr < 0 {
        return Err(format!("SHQueryRecycleBinW returned 0x{:08x}", hr as u32));
    }
    Ok(info.i64NumItems)
}

#[cfg(test)]
mod tests {
    use super::*;

    const GUID: &str = "{01234567-89ab-cdef-0123-456789abcdef}";

    fn good_facts() -> RecycleFacts {
        RecycleFacts {
            file_size: 1024,
            drive_type: Some(DRIVE_FIXED),
            volume_file_system: Some("NTFS".into()),
            volume_guid: Some(GUID.into()),
            nuke_on_delete: DwordValue::Dword(0),
            max_capacity_mib: DwordValue::Dword(1024),
            user_no_recycle_files: DwordValue::Missing,
            machine_no_recycle_files: DwordValue::Missing,
            recycle_bin_query_ok: true,
        }
    }

    fn refusal(facts: &RecycleFacts) -> String {
        recycle_bin_keeps_file(facts).expect_err("the facts should be refused")
    }

    #[test]
    fn a_fixed_volume_with_a_bin_that_keeps_the_file_passes() {
        assert_eq!(recycle_bin_keeps_file(&good_facts()), Ok(()));
        let mut zero_policy = good_facts();
        zero_policy.user_no_recycle_files = DwordValue::Dword(0);
        zero_policy.machine_no_recycle_files = DwordValue::Dword(0);
        assert_eq!(recycle_bin_keeps_file(&zero_policy), Ok(()));
    }

    #[test]
    fn non_fixed_and_unknown_drives_are_refused() {
        for drive_type in [None, Some(0), Some(2), Some(4), Some(5), Some(6)] {
            let mut facts = good_facts();
            facts.drive_type = drive_type;
            assert!(refusal(&facts).contains("fixed local drive"));
        }
    }

    #[test]
    fn volumes_without_ntfs_or_refs_are_refused() {
        for name in ["FAT32", "exFAT"] {
            let mut facts = good_facts();
            facts.volume_file_system = Some(name.into());
            let reason = refusal(&facts);
            assert!(reason.contains(name), "refusal should name {name}: {reason}");
            assert!(reason.contains("Recycle Bin"), "{reason}");
        }
        let mut facts = good_facts();
        facts.volume_file_system = None;
        assert!(refusal(&facts).contains("file system"));
    }

    #[test]
    fn ntfs_and_refs_volumes_pass() {
        for name in ["NTFS", "ReFS"] {
            let mut facts = good_facts();
            facts.volume_file_system = Some(name.into());
            assert_eq!(recycle_bin_keeps_file(&facts), Ok(()));
        }
    }

    #[test]
    fn missing_or_malformed_volume_guid_is_refused() {
        for guid in [
            None,
            Some("Volume{01234567-89ab-cdef-0123-456789abcdef}".to_string()),
            Some("{bad}".to_string()),
            Some("{01234567-89ab-cdef-0123-456789abcde}".to_string()),
            Some("{01234567_89ab_cdef_0123_456789abcdef}".to_string()),
        ] {
            let mut facts = good_facts();
            facts.volume_guid = guid;
            assert!(refusal(&facts).contains("volume GUID"));
        }
    }

    #[test]
    fn missing_nonzero_or_malformed_nuke_on_delete_is_refused() {
        for value in [
            DwordValue::Missing,
            DwordValue::Dword(1),
            DwordValue::Dword(2),
            DwordValue::Malformed("a string".into()),
        ] {
            let mut facts = good_facts();
            facts.nuke_on_delete = value;
            assert!(refusal(&facts).contains("NukeOnDelete"));
        }
    }

    #[test]
    fn missing_zero_or_too_small_max_capacity_is_refused() {
        for value in [
            DwordValue::Missing,
            DwordValue::Dword(0),
            DwordValue::Malformed("a string".into()),
        ] {
            let mut facts = good_facts();
            facts.max_capacity_mib = value;
            assert!(refusal(&facts).contains("MaxCapacity") || refusal(&facts).contains("capacity"));
        }
        let mut facts = good_facts();
        facts.file_size = 1024 * 1024;
        facts.max_capacity_mib = DwordValue::Dword(1);
        assert!(refusal(&facts).contains("does not fit"));
        facts.file_size = 1024 * 1024 + 1;
        facts.max_capacity_mib = DwordValue::Dword(2);
        assert!(refusal(&facts).contains("does not fit"));
        facts.max_capacity_mib = DwordValue::Dword(3);
        assert_eq!(recycle_bin_keeps_file(&facts), Ok(()));
    }

    #[test]
    fn either_no_recycle_files_policy_refuses() {
        for value in [
            DwordValue::Dword(1),
            DwordValue::Dword(2),
            DwordValue::Malformed("a string".into()),
        ] {
            let mut user = good_facts();
            user.user_no_recycle_files = value.clone();
            assert!(refusal(&user).contains("NoRecycleFiles in HKCU"));
            let mut machine = good_facts();
            machine.machine_no_recycle_files = value;
            assert!(refusal(&machine).contains("NoRecycleFiles in HKLM"));
        }
    }

    #[test]
    fn a_failed_recycle_bin_query_is_refused() {
        let mut facts = good_facts();
        facts.recycle_bin_query_ok = false;
        assert!(refusal(&facts).contains("could not be queried"));
    }
}
