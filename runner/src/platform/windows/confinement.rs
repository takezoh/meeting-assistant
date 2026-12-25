//! AppContainer confinement primitives for the Windows backend.
//!
//! A profile is one per-user AppContainer profile. A confined command runs one program as that
//! AppContainer with no capabilities, explicit environment and standard handles, inside a
//! kill-on-close job object supervised with the same limits as the Windows process runner.

use std::ffi::{OsStr, OsString};
use std::fs::{self, File, OpenOptions};
use std::io::{self, Read};
use std::mem::size_of;
use std::net::TcpListener;
use std::os::windows::ffi::{OsStrExt, OsStringExt};
use std::os::windows::fs::{MetadataExt, OpenOptionsExt};
use std::os::windows::io::{AsRawHandle, FromRawHandle, RawHandle};
use std::path::{Path, PathBuf};
use std::ptr::{null, null_mut};
use std::sync::atomic::{AtomicU32, Ordering};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use windows_sys::Win32::Foundation::{
    CloseHandle, ERROR_ACCESS_DENIED, ERROR_ALREADY_EXISTS, ERROR_FILE_NOT_FOUND, ERROR_PATH_NOT_FOUND, GENERIC_READ,
    HANDLE, HANDLE_FLAG_INHERIT, INVALID_HANDLE_VALUE, LocalFree, SetHandleInformation,
};
use windows_sys::Win32::Security::Authorization::{
    ConvertSidToStringSidW, EXPLICIT_ACCESS_W, GRANT_ACCESS, GetNamedSecurityInfoW, REVOKE_ACCESS, SE_FILE_OBJECT,
    SetEntriesInAclW, SetNamedSecurityInfoW, TRUSTEE_IS_SID, TRUSTEE_IS_WELL_KNOWN_GROUP, TRUSTEE_W,
};
use windows_sys::Win32::Security::Isolation::{
    CreateAppContainerProfile, DeleteAppContainerProfile, DeriveAppContainerSidFromAppContainerName,
};
#[cfg(test)]
use windows_sys::Win32::Security::{
    ACCESS_ALLOWED_ACE, ACL_SIZE_INFORMATION, AclSizeInformation, CONTAINER_INHERIT_ACE, GetAce, GetAclInformation,
    OBJECT_INHERIT_ACE,
};
use windows_sys::Win32::Security::{
    ACL, CopySid, CreateWellKnownSid, DACL_SECURITY_INFORMATION, FreeSid, GetLengthSid, GetTokenInformation,
    IsValidSid, NO_INHERITANCE, PSID, SECURITY_ATTRIBUTES, SECURITY_CAPABILITIES, SECURITY_MAX_SID_SIZE,
    SID_AND_ATTRIBUTES, SUB_CONTAINERS_AND_OBJECTS_INHERIT, TOKEN_QUERY, TOKEN_USER, TokenUser,
    UNPROTECTED_DACL_SECURITY_INFORMATION, WELL_KNOWN_SID_TYPE, WinCapabilityInternetClientSid,
};
use windows_sys::Win32::Storage::FileSystem::{
    BY_HANDLE_FILE_INFORMATION, CreateFileW, DELETE, FILE_ATTRIBUTE_DIRECTORY, FILE_ATTRIBUTE_NORMAL,
    FILE_ATTRIBUTE_REPARSE_POINT, FILE_DELETE_CHILD, FILE_FLAG_BACKUP_SEMANTICS, FILE_FLAG_OPEN_REPARSE_POINT,
    FILE_GENERIC_EXECUTE, FILE_GENERIC_READ, FILE_GENERIC_WRITE, FILE_LIST_DIRECTORY, FILE_READ_ATTRIBUTES,
    FILE_SHARE_READ, FILE_SHARE_WRITE, FILE_TRAVERSE, FILE_TYPE_DISK, GetFileInformationByHandle, GetFileType,
    OPEN_EXISTING, SetFileAttributesW, WRITE_DAC, WRITE_OWNER,
};
use windows_sys::Win32::System::Environment::ExpandEnvironmentStringsW;
use windows_sys::Win32::System::Pipes::CreatePipe;
use windows_sys::Win32::System::Registry::{
    HKEY, HKEY_CURRENT_USER, KEY_READ, REG_EXPAND_SZ, REG_SZ, RegCloseKey, RegOpenKeyExW, RegQueryValueExW,
};
use windows_sys::Win32::System::SystemInformation::GetWindowsDirectoryW;
use windows_sys::Win32::System::Threading::{
    CREATE_NO_WINDOW, CREATE_SUSPENDED, CREATE_UNICODE_ENVIRONMENT, CreateProcessW, DeleteProcThreadAttributeList,
    EXTENDED_STARTUPINFO_PRESENT, GetCurrentProcess, InitializeProcThreadAttributeList, LPPROC_THREAD_ATTRIBUTE_LIST,
    OpenProcessToken, PROC_THREAD_ATTRIBUTE_HANDLE_LIST, PROC_THREAD_ATTRIBUTE_SECURITY_CAPABILITIES,
    PROCESS_INFORMATION, STARTF_USESTDHANDLES, STARTUPINFOEXW, UpdateProcThreadAttribute,
};
use windows_sys::Win32::UI::Shell::GetUserProfileDirectoryW;

use super::Completed;
use super::directory::Directory;
use super::process;
use crate::error::{Context, Error, Result};

/// The one profile name production uses for an installation.
pub const PRODUCTION_PROFILE_NAME: &str = "MeetingMinutesRunner";

const READ_EXECUTE_MASK: u32 = FILE_GENERIC_READ | FILE_GENERIC_EXECUTE;
const READ_WRITE_CREATE_DELETE_MASK: u32 =
    FILE_GENERIC_READ | FILE_GENERIC_WRITE | FILE_GENERIC_EXECUTE | DELETE | FILE_DELETE_CHILD;
const HRESULT_ALREADY_EXISTS: i32 = (0x8007_0000u32 | ERROR_ALREADY_EXISTS) as i32;

/// `SE_GROUP_ENABLED` from the Windows SDK; windows-sys gates its module under a feature this backend does not enable.
const SE_GROUP_ENABLED: u32 = 4;

/// The AppContainer capabilities a confined command may receive. The default is no capabilities, so callers
/// that do not opt in cannot accidentally grant a capability.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum Capabilities {
    #[default]
    None,
    InternetClient,
}

impl Capabilities {
    fn well_known_sids(self) -> &'static [WELL_KNOWN_SID_TYPE] {
        match self {
            Capabilities::None => &[],
            Capabilities::InternetClient => &[WinCapabilityInternetClientSid],
        }
    }
}

struct CapabilityStorage {
    _sids: Vec<Vec<u32>>,
    entries: Vec<SID_AND_ATTRIBUTES>,
}

impl CapabilityStorage {
    fn new(capabilities: Capabilities) -> Result<Self> {
        let mut storage = CapabilityStorage {
            _sids: Vec::new(),
            entries: Vec::new(),
        };
        for sid_type in capabilities.well_known_sids() {
            let mut buffer = vec![0u32; (SECURITY_MAX_SID_SIZE as usize).div_ceil(4)];
            let mut size = SECURITY_MAX_SID_SIZE;
            // SAFETY: the buffer holds any well-known SID, `size` is its capacity and a null domain SID is allowed.
            let ok = unsafe { CreateWellKnownSid(*sid_type, null_mut(), buffer.as_mut_ptr() as PSID, &mut size) };
            if ok == 0 {
                return Err(Error::new(format!(
                    "building the AppContainer capability SID: {}",
                    io::Error::last_os_error()
                )));
            }
            let sid: PSID = buffer.as_mut_ptr() as PSID;
            storage._sids.push(buffer);
            storage.entries.push(SID_AND_ATTRIBUTES {
                Sid: sid,
                Attributes: SE_GROUP_ENABLED,
            });
        }
        Ok(storage)
    }

    fn as_mut_ptr(&mut self) -> *mut SID_AND_ATTRIBUTES {
        if self.entries.is_empty() {
            null_mut()
        } else {
            self.entries.as_mut_ptr()
        }
    }

    fn len(&self) -> u32 {
        self.entries.len() as u32
    }
}

/// The explicit access masks a runner-owned folder can grant to a profile.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum GrantAccess {
    /// Read and execute/traverse, without writing or changing permissions.
    ReadExecute,
    /// Read, write, create and delete below the folder, without changing permissions or ownership.
    ReadWriteCreateDelete,
}

impl GrantAccess {
    pub fn mask(self) -> u32 {
        match self {
            GrantAccess::ReadExecute => READ_EXECUTE_MASK,
            GrantAccess::ReadWriteCreateDelete => READ_WRITE_CREATE_DELETE_MASK,
        }
    }
}

/// An owned copy of a profile's security identifier.
#[derive(Clone, PartialEq, Eq)]
pub struct ProfileSid(Vec<u8>);

impl std::fmt::Debug for ProfileSid {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("ProfileSid")
    }
}

impl ProfileSid {
    fn as_ptr(&self) -> PSID {
        self.0.as_ptr() as PSID
    }

    unsafe fn copy_from_raw(sid: PSID) -> Result<ProfileSid> {
        // SAFETY: the caller passes a valid SID pointer from an AppContainer API.
        if sid.is_null() || unsafe { IsValidSid(sid) } == 0 {
            return Err(Error::new("AppContainer profile returned an invalid SID"));
        }
        // SAFETY: the SID is valid and its length is available.
        let length = unsafe { GetLengthSid(sid) } as usize;
        if length == 0 {
            return Err(Error::new("AppContainer profile returned an empty SID"));
        }
        let mut bytes = vec![0u8; length];
        // SAFETY: the destination buffer has the SID's length and both pointers are valid.
        if unsafe { CopySid(length as u32, bytes.as_mut_ptr() as PSID, sid) } == 0 {
            return Err(Error::new(format!(
                "copying the AppContainer SID: {}",
                io::Error::last_os_error()
            )));
        }
        Ok(ProfileSid(bytes))
    }

    pub fn sid_string(&self) -> Result<String> {
        let mut text: *mut u16 = null_mut();
        // SAFETY: `self` holds a valid SID and `text` is a valid out pointer.
        if unsafe { ConvertSidToStringSidW(self.as_ptr(), &mut text) } == 0 {
            return Err(Error::new(format!(
                "converting the AppContainer SID to text: {}",
                io::Error::last_os_error()
            )));
        }
        if text.is_null() {
            return Err(Error::new("converting the AppContainer SID to text returned nothing"));
        }
        let mut length = 0usize;
        // SAFETY: the API returned a NUL-terminated wide string.
        while unsafe { *text.add(length) } != 0 {
            length += 1;
        }
        // SAFETY: the counted range is inside the returned string.
        let value = OsString::from_wide(unsafe { std::slice::from_raw_parts(text, length) })
            .to_string_lossy()
            .into_owned();
        // SAFETY: the API allocated `text` with LocalAlloc.
        unsafe { LocalFree(text as _) };
        Ok(value)
    }
}

/// A named AppContainer profile and its SID.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Profile {
    name: String,
    sid: ProfileSid,
}

impl Profile {
    pub fn name(&self) -> &str {
        &self.name
    }

    pub fn sid(&self) -> &ProfileSid {
        &self.sid
    }

    pub fn folder(&self) -> Result<PathBuf> {
        profile_folder(&self.name)
    }

    pub fn empty_folder(&self) -> Result<()> {
        empty_profile_folder(&self.name)
    }
}

/// An absolute program, its argument vector, a trusted working directory and the caller's environment additions.
#[derive(Debug, Clone)]
pub struct ConfinedCommand {
    pub program: PathBuf,
    pub arguments: Vec<OsString>,
    pub working_directory: PathBuf,
    pub environment: Vec<(OsString, OsString)>,
}

/// The result of the offline AppContainer self-check.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SelfCheckResult {
    pub passed: bool,
    pub failures: Vec<String>,
}

fn validate_profile_name(name: &str) -> Result<()> {
    if name.is_empty()
        || name.len() > 64
        || !name
            .chars()
            .all(|character| character.is_ascii_alphanumeric() || matches!(character, '.' | '-' | '_'))
        || name == "."
        || name == ".."
    {
        return Err(Error::new(format!("invalid AppContainer profile name {name:?}")));
    }
    Ok(())
}

fn wide_str(text: &str) -> Result<Vec<u16>> {
    wide_os(OsStr::new(text))
}

fn wide_os(text: &OsStr) -> Result<Vec<u16>> {
    let mut units: Vec<u16> = text.encode_wide().collect();
    if units.contains(&0) {
        return Err(Error::new("text contains a NUL character"));
    }
    units.push(0);
    Ok(units)
}

pub(crate) fn user_profile_directory() -> Result<OsString> {
    let mut token: HANDLE = null_mut();
    // SAFETY: the current process pseudo handle and out token pointer are valid for the call.
    if unsafe { OpenProcessToken(GetCurrentProcess(), TOKEN_QUERY, &mut token) } == 0 {
        return Err(Error::new(format!(
            "opening the current process token: {}",
            io::Error::last_os_error()
        )));
    }
    let result = (|| {
        let mut needed = 0u32;
        // SAFETY: the first call sizes the buffer; a null buffer is expected to fail with size.
        unsafe { GetUserProfileDirectoryW(token, null_mut(), &mut needed) };
        if needed == 0 {
            return Err(Error::new(format!(
                "sizing the user profile directory: {}",
                io::Error::last_os_error()
            )));
        }
        let mut buffer = vec![0u16; needed as usize + 1];
        let mut size = buffer.len() as u32;
        // SAFETY: the buffer is large enough and writable for the call.
        if unsafe { GetUserProfileDirectoryW(token, buffer.as_mut_ptr(), &mut size) } == 0 {
            return Err(Error::new(format!(
                "reading the user profile directory: {}",
                io::Error::last_os_error()
            )));
        }
        let length = buffer.iter().position(|unit| *unit == 0).unwrap_or(size as usize);
        Ok(OsString::from_wide(&buffer[..length]))
    })();
    // SAFETY: the token handle was opened above and is not used again.
    unsafe { CloseHandle(token) };
    result
}

fn registry_string(key_path: &str, value_name: &str) -> Result<Option<String>> {
    let key_wide = wide_str(key_path)?;
    let mut key: HKEY = null_mut();
    // SAFETY: the key path is a valid wide string and the out handle pointer is valid.
    let status = unsafe { RegOpenKeyExW(HKEY_CURRENT_USER, key_wide.as_ptr(), 0, KEY_READ, &mut key) };
    if status == ERROR_FILE_NOT_FOUND || status == ERROR_PATH_NOT_FOUND {
        return Ok(None);
    }
    if status != 0 {
        return Err(Error::new(format!(
            "opening the known-folder registry key: {}",
            io::Error::from_raw_os_error(status as i32)
        )));
    }
    let name_wide = wide_str(value_name)?;
    let result = (|| {
        let mut kind = 0u32;
        let mut size = 0u32;
        // SAFETY: the key handle is open and the pointers are valid for the size query.
        let status = unsafe { RegQueryValueExW(key, name_wide.as_ptr(), null(), &mut kind, null_mut(), &mut size) };
        if status == ERROR_FILE_NOT_FOUND {
            return Ok(None);
        }
        if status != 0 {
            return Err(Error::new(format!(
                "reading the known-folder registry value: {}",
                io::Error::from_raw_os_error(status as i32)
            )));
        }
        if kind != REG_SZ && kind != REG_EXPAND_SZ {
            return Err(Error::new(format!(
                "the known-folder registry value has an unexpected type {kind}"
            )));
        }
        let mut bytes = vec![0u8; size as usize];
        // SAFETY: the buffer has room for the requested size and the key handle is open.
        let status = unsafe {
            RegQueryValueExW(
                key,
                name_wide.as_ptr(),
                null(),
                &mut kind,
                bytes.as_mut_ptr(),
                &mut size,
            )
        };
        if status != 0 {
            return Err(Error::new(format!(
                "reading the known-folder registry value: {}",
                io::Error::from_raw_os_error(status as i32)
            )));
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
    })();
    // SAFETY: the key handle was opened above and is closed once.
    unsafe { RegCloseKey(key) };
    result
}

fn known_local_appdata() -> Result<OsString> {
    // SHGetKnownFolderPath expands %USERPROFILE% from the caller's environment, which tests override.
    // Read the known-folder registry definition and expand %USERPROFILE% from the token's profile.
    let raw = registry_string(
        r"Software\Microsoft\Windows\CurrentVersion\Explorer\User Shell Folders",
        "Local AppData",
    )?
    .or(registry_string(
        r"Software\Microsoft\Windows\CurrentVersion\Explorer\Shell Folders",
        "Local AppData",
    )?)
    .unwrap_or_else(|| {
        let profile = user_profile_directory()
            .map(|path| path.to_string_lossy().into_owned())
            .unwrap_or_default();
        format!("{profile}\\AppData\\Local")
    });
    let mut value = raw;
    if value.to_ascii_lowercase().contains("%userprofile%") {
        let profile = user_profile_directory()?.to_string_lossy().into_owned();
        // The user profile path comes from the token, not the overridable USERPROFILE variable.
        loop {
            let lower = value.to_ascii_lowercase();
            let Some(index) = lower.find("%userprofile%") else {
                break;
            };
            value.replace_range(index..index + "%userprofile%".len(), &profile);
        }
    }
    if value.contains('%') {
        let source = wide_str(&value)?;
        // SAFETY: `source` is a valid wide string and a null destination asks for the size.
        let needed = unsafe { ExpandEnvironmentStringsW(source.as_ptr(), null_mut(), 0) };
        if needed == 0 {
            return Err(Error::new(format!(
                "expanding the LocalAppData known folder path: {}",
                io::Error::last_os_error()
            )));
        }
        let mut buffer = vec![0u16; needed as usize + 1];
        // SAFETY: the buffer is large enough and writable for the expansion.
        let written = unsafe { ExpandEnvironmentStringsW(source.as_ptr(), buffer.as_mut_ptr(), buffer.len() as u32) };
        if written == 0 || written as usize > buffer.len() {
            return Err(Error::new(format!(
                "expanding the LocalAppData known folder path: {}",
                io::Error::last_os_error()
            )));
        }
        let length = buffer.iter().position(|unit| *unit == 0).unwrap_or(written as usize);
        value = OsString::from_wide(&buffer[..length]).to_string_lossy().into_owned();
    }
    Ok(OsString::from(value))
}

fn windows_directory() -> Result<OsString> {
    let mut buffer = vec![0u16; 260];
    loop {
        // SAFETY: `buffer` is a valid writable wide buffer of its stated length.
        let length = unsafe { GetWindowsDirectoryW(buffer.as_mut_ptr(), buffer.len() as u32) };
        if length == 0 {
            return Err(Error::new(format!(
                "finding the Windows directory: {}",
                io::Error::last_os_error()
            )));
        }
        if length as usize >= buffer.len() {
            buffer.resize(length as usize + 1, 0);
            continue;
        }
        return Ok(OsString::from_wide(&buffer[..length as usize]));
    }
}

fn system_program(name: &str) -> Result<PathBuf> {
    let windows = windows_directory()?;
    Ok(PathBuf::from(windows).join("System32").join(name))
}

#[cfg(any(test, debug_assertions))]
fn guard_production_name(operation: &str, name: &str) -> Result<()> {
    if name == PRODUCTION_PROFILE_NAME {
        return Err(Error::new(format!(
            "refusing to {operation} the production AppContainer profile {PRODUCTION_PROFILE_NAME} in a test or debug build; use a test installation with a MeetingMinutesRunner.Test.* profile"
        )));
    }
    Ok(())
}

#[cfg(not(any(test, debug_assertions)))]
fn guard_production_name(_operation: &str, _name: &str) -> Result<()> {
    Ok(())
}

#[cfg(any(test, debug_assertions))]
fn guard_production_sid(operation: &str, sid: &ProfileSid) -> Result<()> {
    if let Ok(production) = derive_profile_sid_raw(PRODUCTION_PROFILE_NAME)
        && *sid == production
    {
        return Err(Error::new(format!(
            "refusing to {operation} permissions for the production AppContainer profile {PRODUCTION_PROFILE_NAME} in a test or debug build; use a test installation with a MeetingMinutesRunner.Test.* profile"
        )));
    }
    Ok(())
}

#[cfg(not(any(test, debug_assertions)))]
fn guard_production_sid(_operation: &str, _sid: &ProfileSid) -> Result<()> {
    Ok(())
}

/// Creates the profile by name if missing and returns its SID.
pub fn create_profile(name: &str) -> Result<Profile> {
    guard_production_name("create", name)?;
    validate_profile_name(name)?;
    let wide_name = wide_str(name)?;
    let mut raw_sid: PSID = null_mut();
    // SAFETY: the name is a valid NUL-terminated wide string and the out pointer is valid.
    let hr = unsafe {
        CreateAppContainerProfile(
            wide_name.as_ptr(),
            wide_name.as_ptr(),
            wide_name.as_ptr(),
            null(),
            0,
            &mut raw_sid,
        )
    };
    if hr == 0 {
        // SAFETY: the API returned a SID owned by the caller.
        let copied = unsafe { ProfileSid::copy_from_raw(raw_sid) };
        if !raw_sid.is_null() {
            // SAFETY: the API requires freeing the SID with FreeSid.
            unsafe { FreeSid(raw_sid) };
        }
        return Ok(Profile {
            name: name.to_string(),
            sid: copied?,
        });
    }
    if hr == HRESULT_ALREADY_EXISTS {
        return Ok(Profile {
            name: name.to_string(),
            sid: derive_profile_sid(name)?,
        });
    }
    Err(Error::new(format!(
        "creating AppContainer profile {name}: HRESULT 0x{:08x}",
        hr as u32
    )))
}

/// Derives the profile SID for a profile name without needing the profile to exist first.
pub fn derive_profile_sid(name: &str) -> Result<ProfileSid> {
    guard_production_name("derive the SID of", name)?;
    derive_profile_sid_raw(name)
}

fn derive_profile_sid_raw(name: &str) -> Result<ProfileSid> {
    validate_profile_name(name)?;
    let wide_name = wide_str(name)?;
    let mut raw_sid: PSID = null_mut();
    // SAFETY: the name is a valid NUL-terminated wide string and the out pointer is valid.
    let hr = unsafe { DeriveAppContainerSidFromAppContainerName(wide_name.as_ptr(), &mut raw_sid) };
    if hr != 0 {
        return Err(Error::new(format!(
            "deriving AppContainer SID for {name}: HRESULT 0x{:08x}",
            hr as u32
        )));
    }
    // SAFETY: the API returned a SID owned by the caller.
    let copied = unsafe { ProfileSid::copy_from_raw(raw_sid) };
    if !raw_sid.is_null() {
        // SAFETY: the API requires freeing the SID with FreeSid.
        unsafe { FreeSid(raw_sid) };
    }
    copied
}

/// The profile's own package folder under the real known-folder LocalAppData.
pub fn profile_folder(name: &str) -> Result<PathBuf> {
    validate_profile_name(name)?;
    let local = known_local_appdata()?;
    Ok(PathBuf::from(local).join("Packages").join(name))
}

fn profile_mapping_exists(name: &str) -> Result<bool> {
    let sid = derive_profile_sid(name)?;
    let sid_text = sid.sid_string()?;
    let key = format!(
        r"Software\Classes\Local Settings\Software\Microsoft\Windows\CurrentVersion\AppContainer\Mappings\{sid_text}"
    );
    let wide_key = wide_str(&key)?;
    let mut handle: HKEY = null_mut();
    // SAFETY: the key is a valid wide string and the out handle is valid.
    let status = unsafe { RegOpenKeyExW(HKEY_CURRENT_USER, wide_key.as_ptr(), 0, KEY_READ, &mut handle) };
    if status == 0 {
        // SAFETY: the key handle was opened above.
        unsafe { RegCloseKey(handle) };
        Ok(true)
    } else if status == ERROR_FILE_NOT_FOUND || status == ERROR_PATH_NOT_FOUND {
        Ok(false)
    } else {
        Err(Error::new(format!("reading AppContainer mappings: error {status}")))
    }
}

/// Whether the profile's AppContainer mapping or package folder exists.
pub fn profile_present(name: &str) -> Result<bool> {
    guard_production_name("check", name)?;
    validate_profile_name(name)?;
    if profile_mapping_exists(name)? {
        return Ok(true);
    }
    let folder = profile_folder(name)?;
    match fs::symlink_metadata(&folder) {
        Ok(_) => Ok(true),
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(false),
        Err(error) => Err(error).context(|| format!("reading {}", folder.display())),
    }
}

/// Loads an existing profile by name without creating it.
pub fn existing_profile(name: &str) -> Result<Profile> {
    guard_production_name("open", name)?;
    validate_profile_name(name)?;
    if !profile_present(name)? {
        return Err(Error::new(format!(
            "AppContainer profile {name} is missing; turn the lane on with setup"
        )));
    }
    Ok(Profile {
        name: name.to_string(),
        sid: derive_profile_sid(name)?,
    })
}

/// Deletes the profile by name, doing nothing when it is already missing.
pub fn delete_profile(name: &str) -> Result<()> {
    guard_production_name("delete", name)?;
    validate_profile_name(name)?;
    let empty_error = empty_profile_folder(name).err();
    let wide_name = wide_str(name)?;
    // SAFETY: the name is a valid NUL-terminated wide string.
    let hr = unsafe { DeleteAppContainerProfile(wide_name.as_ptr()) };
    if hr != 0 {
        return Err(Error::new(format!(
            "deleting AppContainer profile {name}: HRESULT 0x{:08x}{}",
            hr as u32,
            empty_error
                .as_ref()
                .map(|error| format!("; emptying before deletion also failed: {error}"))
                .unwrap_or_default()
        )));
    }
    let folder = profile_folder(name)?;
    match fs::symlink_metadata(&folder) {
        Ok(_) => Err(Error::new(format!(
            "AppContainer profile {name} was deleted but its folder {} still exists",
            folder.display()
        ))),
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(()),
        Err(error) => Err(error).context(|| format!("reading {}", folder.display())),
    }
}

struct HandleGuard(HANDLE);

impl HandleGuard {
    fn into_file(mut self) -> File {
        let handle = std::mem::replace(&mut self.0, null_mut());
        // SAFETY: the handle is an owned pipe end created by CreatePipe and transferred once.
        unsafe { File::from_raw_handle(handle as RawHandle) }
    }

    fn set_inheritable(&self) -> io::Result<()> {
        // SAFETY: the handle is open and the call changes only its inheritance flag.
        if unsafe { SetHandleInformation(self.0, HANDLE_FLAG_INHERIT, HANDLE_FLAG_INHERIT) } == 0 {
            Err(io::Error::last_os_error())
        } else {
            Ok(())
        }
    }
}

impl Drop for HandleGuard {
    fn drop(&mut self) {
        if !self.0.is_null() && self.0 != INVALID_HANDLE_VALUE {
            // SAFETY: the handle is owned by this guard and closed once.
            unsafe { CloseHandle(self.0) };
        }
    }
}

struct Pipe {
    read: HandleGuard,
    write: HandleGuard,
}

fn create_pipe() -> Result<Pipe> {
    let mut read: HANDLE = null_mut();
    let mut write: HANDLE = null_mut();
    let mut attributes: SECURITY_ATTRIBUTES = unsafe { std::mem::zeroed() };
    attributes.nLength = size_of::<SECURITY_ATTRIBUTES>() as u32;
    attributes.bInheritHandle = 0;
    // SAFETY: the out pointers are valid and the security attributes are initialized.
    if unsafe { CreatePipe(&mut read, &mut write, &attributes, 0) } == 0 {
        return Err(Error::new(format!(
            "creating a pipe for a confined process: {}",
            io::Error::last_os_error()
        )));
    }
    Ok(Pipe {
        read: HandleGuard(read),
        write: HandleGuard(write),
    })
}

fn open_nul_for_stdin() -> Result<HandleGuard> {
    let path = wide_str(r"\\.\NUL")?;
    let mut attributes: SECURITY_ATTRIBUTES = unsafe { std::mem::zeroed() };
    attributes.nLength = size_of::<SECURITY_ATTRIBUTES>() as u32;
    attributes.bInheritHandle = 1;
    // SAFETY: the path is a valid wide string, attributes are initialized, and the result is checked.
    let handle = unsafe {
        CreateFileW(
            path.as_ptr(),
            GENERIC_READ,
            FILE_SHARE_READ | FILE_SHARE_WRITE,
            &attributes,
            OPEN_EXISTING,
            FILE_ATTRIBUTE_NORMAL,
            null_mut(),
        )
    };
    if handle == INVALID_HANDLE_VALUE || handle.is_null() {
        return Err(Error::new(format!(
            "opening NUL for a confined process: {}",
            io::Error::last_os_error()
        )));
    }
    Ok(HandleGuard(handle))
}

fn open_entry(path: &Path) -> io::Result<File> {
    OpenOptions::new()
        .access_mode(FILE_READ_ATTRIBUTES)
        .share_mode(FILE_SHARE_READ | FILE_SHARE_WRITE)
        .custom_flags(FILE_FLAG_BACKUP_SEMANTICS | FILE_FLAG_OPEN_REPARSE_POINT)
        .open(path)
}

fn open_pinned_directory(path: &Path) -> io::Result<File> {
    let file = OpenOptions::new()
        .access_mode(FILE_LIST_DIRECTORY | FILE_TRAVERSE | FILE_READ_ATTRIBUTES)
        .share_mode(FILE_SHARE_READ | FILE_SHARE_WRITE)
        .custom_flags(FILE_FLAG_BACKUP_SEMANTICS | FILE_FLAG_OPEN_REPARSE_POINT)
        .open(path)?;
    let info = file_info(&file)?;
    if info.dwFileAttributes & FILE_ATTRIBUTE_REPARSE_POINT != 0
        || info.dwFileAttributes & FILE_ATTRIBUTE_DIRECTORY == 0
        || file_type(&file) != FILE_TYPE_DISK
    {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            format!("{} is not a plain directory", path.display()),
        ));
    }
    Ok(file)
}

fn file_info(file: &File) -> io::Result<BY_HANDLE_FILE_INFORMATION> {
    let mut info: BY_HANDLE_FILE_INFORMATION = unsafe { std::mem::zeroed() };
    // SAFETY: the handle is live and `info` is a valid destination.
    let ok = unsafe { GetFileInformationByHandle(file.as_raw_handle() as HANDLE, &mut info) };
    if ok == 0 {
        Err(io::Error::last_os_error())
    } else {
        Ok(info)
    }
}

fn file_type(file: &File) -> u32 {
    // SAFETY: the handle is live for the call.
    unsafe { GetFileType(file.as_raw_handle() as HANDLE) }
}

/// The current user's SID as text, such as `S-1-5-21-...`, which names the user's folder in a Recycle Bin.
pub(crate) fn current_user_sid_text() -> Result<String> {
    ProfileSid(current_user_sid()?).sid_string()
}

/// The current user's SID, as the bytes of a SID structure.
pub(crate) fn current_user_sid_bytes() -> Result<Vec<u8>> {
    current_user_sid()
}

fn current_user_sid() -> Result<Vec<u8>> {
    let mut token: HANDLE = null_mut();
    // SAFETY: the current process pseudo handle and out token pointer are valid for the call.
    if unsafe { OpenProcessToken(GetCurrentProcess(), TOKEN_QUERY, &mut token) } == 0 {
        return Err(Error::new(format!(
            "opening the current process token: {}",
            io::Error::last_os_error()
        )));
    }
    let result = (|| {
        let mut needed = 0u32;
        // SAFETY: the first call sizes the buffer; a null buffer is expected to fail with size.
        unsafe { GetTokenInformation(token, TokenUser, null_mut(), 0, &mut needed) };
        if needed == 0 {
            return Err(Error::new(format!(
                "sizing the process user SID: {}",
                io::Error::last_os_error()
            )));
        }
        let mut buffer = vec![0u8; needed as usize];
        // SAFETY: the buffer has the size the API requested and is valid for writing.
        if unsafe {
            GetTokenInformation(
                token,
                TokenUser,
                buffer.as_mut_ptr() as *mut core::ffi::c_void,
                needed,
                &mut needed,
            )
        } == 0
        {
            return Err(Error::new(format!(
                "reading the process user SID: {}",
                io::Error::last_os_error()
            )));
        }
        // SAFETY: the API filled the buffer with a TOKEN_USER at its start.
        let user = unsafe { &*(buffer.as_ptr() as *const TOKEN_USER) };
        let sid = user.User.Sid;
        if sid.is_null() {
            return Err(Error::new("the process user SID is missing"));
        }
        // SAFETY: the SID pointer belongs to the valid TOKEN_USER buffer.
        let length = unsafe { GetLengthSid(sid) } as usize;
        let mut bytes = vec![0u8; length];
        // SAFETY: both buffers are valid for the copy.
        if unsafe { CopySid(length as u32, bytes.as_mut_ptr() as PSID, sid) } == 0 {
            return Err(Error::new(format!(
                "copying the process user SID: {}",
                io::Error::last_os_error()
            )));
        }
        Ok(bytes)
    })();
    // SAFETY: the token handle was opened above and is not used again.
    unsafe { CloseHandle(token) };
    result
}

fn reset_acl(path: &Path) -> Result<()> {
    let user = current_user_sid()?;
    let wide_path = wide_os(path.as_os_str())?;
    let mut entry: EXPLICIT_ACCESS_W = unsafe { std::mem::zeroed() };
    entry.grfAccessPermissions = windows_sys::Win32::Storage::FileSystem::FILE_ALL_ACCESS;
    entry.grfAccessMode = windows_sys::Win32::Security::Authorization::SET_ACCESS;
    entry.grfInheritance = SUB_CONTAINERS_AND_OBJECTS_INHERIT;
    entry.Trustee = TRUSTEE_W {
        pMultipleTrustee: null_mut(),
        MultipleTrusteeOperation: 0,
        TrusteeForm: TRUSTEE_IS_SID,
        TrusteeType: windows_sys::Win32::Security::Authorization::TRUSTEE_IS_USER,
        ptstrName: user.as_ptr() as *mut u16,
    };
    let mut new_acl: *mut ACL = null_mut();
    // SAFETY: the explicit entry is valid and a null old ACL builds a fresh ACL for this entry.
    let status = unsafe { SetEntriesInAclW(1, &entry, null(), &mut new_acl) };
    if status != 0 {
        return Err(Error::new(format!(
            "resetting permissions of {}: {}",
            path.display(),
            io::Error::from_raw_os_error(status as i32)
        )));
    }
    // SAFETY: the path is a valid wide string and the new ACL was built above.
    let status = unsafe {
        SetNamedSecurityInfoW(
            wide_path.as_ptr(),
            SE_FILE_OBJECT,
            DACL_SECURITY_INFORMATION | UNPROTECTED_DACL_SECURITY_INFORMATION,
            null_mut(),
            null_mut(),
            new_acl,
            null_mut(),
        )
    };
    if !new_acl.is_null() {
        // SAFETY: SetEntriesInAclW allocated the ACL with LocalAlloc.
        unsafe { LocalFree(new_acl as _) };
    }
    if status != 0 {
        return Err(Error::new(format!(
            "resetting permissions of {}: {}",
            path.display(),
            io::Error::from_raw_os_error(status as i32)
        )));
    }
    Ok(())
}

fn remove_plain_entry(path: &Path, is_directory: bool, reset_allowed: bool) -> Result<()> {
    let first = if is_directory {
        fs::remove_dir(path)
    } else {
        fs::remove_file(path)
    };
    match first {
        Ok(()) => Ok(()),
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(()),
        Err(error) => {
            if !reset_allowed {
                return Err(error).context(|| format!("removing {}", path.display()));
            }
            let first_error = error;
            reset_acl(path).context(|| format!("resetting permissions of {}", path.display()))?;
            if !is_directory {
                let wide = wide_os(path.as_os_str())?;
                // SAFETY: clearing the read-only attribute of a regular file we are deleting is intended.
                unsafe { SetFileAttributesW(wide.as_ptr(), FILE_ATTRIBUTE_NORMAL) };
            }
            let second = if is_directory {
                fs::remove_dir(path)
            } else {
                fs::remove_file(path)
            };
            match second {
                Ok(()) => Ok(()),
                Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(()),
                Err(error) => Err(Error::new(format!(
                    "removing {}: {first_error}; after resetting its permissions: {error}",
                    path.display()
                ))),
            }
        }
    }
}

fn remove_entry(path: &Path, reset_allowed: bool) -> Result<()> {
    let file = match open_entry(path) {
        Ok(file) => file,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(()),
        Err(error) if reset_allowed && error.raw_os_error() == Some(ERROR_ACCESS_DENIED as i32) => {
            reset_acl(path).context(|| format!("resetting permissions of {}", path.display()))?;
            match open_entry(path) {
                Ok(file) => file,
                Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(()),
                Err(error) => return Err(error).context(|| format!("opening {}", path.display())),
            }
        }
        Err(error) => return Err(error).context(|| format!("opening {}", path.display())),
    };
    let info = file_info(&file).context(|| format!("reading {}", path.display()))?;
    if file_type(&file) != FILE_TYPE_DISK {
        return Err(Error::new(format!(
            "refusing to empty the non-disk entry {}",
            path.display()
        )));
    }
    let attributes = info.dwFileAttributes;
    if attributes & FILE_ATTRIBUTE_REPARSE_POINT != 0 {
        let is_directory = attributes & FILE_ATTRIBUTE_DIRECTORY != 0;
        drop(file);
        let result = if is_directory {
            fs::remove_dir(path)
        } else {
            fs::remove_file(path)
        };
        return match result {
            Ok(()) => Ok(()),
            Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(()),
            Err(error) => Err(error).context(|| format!("removing link {}", path.display())),
        };
    }
    if attributes & FILE_ATTRIBUTE_DIRECTORY != 0 {
        clear_directory(path, false, reset_allowed).context(|| format!("emptying {}", path.display()))?;
        drop(file);
        return remove_plain_entry(path, true, reset_allowed);
    }
    if info.nNumberOfLinks != 1 {
        return Err(Error::new(format!(
            "refusing to empty the hard-linked file {}",
            path.display()
        )));
    }
    drop(file);
    remove_plain_entry(path, false, reset_allowed)
}

fn clear_directory(directory: &Path, preserve_storage: bool, reset_allowed: bool) -> Result<()> {
    let mut entries = Vec::new();
    match fs::read_dir(directory) {
        Ok(reader) => {
            for entry in reader {
                let entry = entry.context(|| format!("reading entries in {}", directory.display()))?;
                entries.push(entry.path());
            }
        }
        Err(error)
            if reset_allowed
                && (error.raw_os_error() == Some(ERROR_ACCESS_DENIED as i32)
                    || error.kind() == io::ErrorKind::PermissionDenied) =>
        {
            reset_acl(directory).context(|| format!("resetting permissions of {}", directory.display()))?;
            for entry in fs::read_dir(directory).context(|| format!("reading entries in {}", directory.display()))? {
                let entry = entry.context(|| format!("reading entries in {}", directory.display()))?;
                entries.push(entry.path());
            }
        }
        Err(error) => return Err(error).context(|| format!("reading entries in {}", directory.display())),
    }
    for path in entries {
        if preserve_storage
            && path
                .file_name()
                .is_some_and(|name| name.to_string_lossy().eq_ignore_ascii_case("AC"))
        {
            let file =
                open_entry(&path).context(|| format!("opening the profile storage folder {}", path.display()))?;
            let info = file_info(&file).context(|| format!("reading {}", path.display()))?;
            if info.dwFileAttributes & FILE_ATTRIBUTE_REPARSE_POINT != 0
                || info.dwFileAttributes & FILE_ATTRIBUTE_DIRECTORY == 0
                || file_type(&file) != FILE_TYPE_DISK
            {
                return Err(Error::new(format!(
                    "profile storage folder {} is not a plain directory",
                    path.display()
                )));
            }
            clear_directory(&path, false, true)?;
            drop(file);
        } else {
            remove_entry(&path, reset_allowed)?;
        }
    }
    Ok(())
}

/// Empties the profile's own package folder without following links.
pub fn empty_profile_folder(name: &str) -> Result<()> {
    validate_profile_name(name)?;
    let folder = profile_folder(name)?;
    match fs::symlink_metadata(&folder) {
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(()),
        Err(error) => return Err(error).context(|| format!("reading {}", folder.display())),
        Ok(metadata) => {
            if metadata.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT != 0
                || metadata.file_attributes() & FILE_ATTRIBUTE_DIRECTORY == 0
            {
                return Err(Error::new(format!(
                    "profile folder {} is not a plain directory",
                    folder.display()
                )));
            }
        }
    }
    let _root = open_pinned_directory(&folder).context(|| format!("opening {}", folder.display()))?;
    clear_directory(&folder, true, true).context(|| format!("emptying {}", folder.display()))
}

fn validate_grant_folder(folder: &Path) -> Result<PathBuf> {
    let plain = super::plain_path(folder.to_path_buf())?;
    if !plain.is_absolute() {
        return Err(Error::new(format!(
            "grant folder is not absolute: {}",
            folder.display()
        )));
    }
    let file = open_pinned_directory(&plain).context(|| format!("opening grant folder {}", plain.display()))?;
    drop(file);
    Ok(plain)
}

fn apply_ace(folder: &Path, sid: &ProfileSid, mode: i32, mask: u32, inheritance: u32) -> Result<()> {
    let wide_folder = wide_os(folder.as_os_str())?;
    let mut old_dacl: *mut ACL = null_mut();
    let mut descriptor: PSID = null_mut();
    // SAFETY: the path is a valid wide string and the out pointers are valid.
    let status = unsafe {
        GetNamedSecurityInfoW(
            wide_folder.as_ptr(),
            SE_FILE_OBJECT,
            DACL_SECURITY_INFORMATION,
            null_mut(),
            null_mut(),
            &mut old_dacl,
            null_mut(),
            &mut descriptor,
        )
    };
    if status != 0 {
        return Err(Error::new(format!(
            "reading permissions of {}: {}",
            folder.display(),
            io::Error::from_raw_os_error(status as i32)
        )));
    }
    let result = (|| {
        let mut entry: EXPLICIT_ACCESS_W = unsafe { std::mem::zeroed() };
        entry.grfAccessPermissions = mask;
        entry.grfAccessMode = mode;
        entry.grfInheritance = inheritance;
        entry.Trustee = TRUSTEE_W {
            pMultipleTrustee: null_mut(),
            MultipleTrusteeOperation: 0,
            TrusteeForm: TRUSTEE_IS_SID,
            TrusteeType: TRUSTEE_IS_WELL_KNOWN_GROUP,
            ptstrName: sid.as_ptr() as *mut u16,
        };
        let mut new_acl: *mut ACL = null_mut();
        // SAFETY: the explicit entry and old ACL pointers are valid for the call.
        let status = unsafe { SetEntriesInAclW(1, &entry, old_dacl, &mut new_acl) };
        if status != 0 {
            return Err(Error::new(format!(
                "building the access entry for {}: {}",
                folder.display(),
                io::Error::from_raw_os_error(status as i32)
            )));
        }
        // SAFETY: the path is a valid wide string and the new ACL was built above.
        let status = unsafe {
            SetNamedSecurityInfoW(
                wide_folder.as_ptr(),
                SE_FILE_OBJECT,
                DACL_SECURITY_INFORMATION,
                null_mut(),
                null_mut(),
                new_acl,
                null_mut(),
            )
        };
        if !new_acl.is_null() {
            // SAFETY: SetEntriesInAclW allocated the ACL with LocalAlloc.
            unsafe { LocalFree(new_acl as _) };
        }
        if status != 0 {
            return Err(Error::new(format!(
                "setting permissions on {}: {}",
                folder.display(),
                io::Error::from_raw_os_error(status as i32)
            )));
        }
        Ok(())
    })();
    if !descriptor.is_null() {
        // SAFETY: GetNamedSecurityInfoW allocated the descriptor with LocalAlloc.
        unsafe { LocalFree(descriptor as _) };
    }
    result
}

/// Adds an explicit inheritable access entry for the profile SID on one folder.
pub fn add_grant(folder: &Path, sid: &ProfileSid, access: GrantAccess) -> Result<()> {
    guard_production_sid("grant", sid)?;
    let folder = validate_grant_folder(folder)?;
    let mask = access.mask();
    if mask & (WRITE_DAC | WRITE_OWNER) != 0 || mask & windows_sys::Win32::Foundation::GENERIC_ALL != 0 {
        return Err(Error::new(
            "refusing to grant permission to change permissions or ownership",
        ));
    }
    apply_ace(&folder, sid, GRANT_ACCESS, mask, SUB_CONTAINERS_AND_OBJECTS_INHERIT)
}

/// Removes the explicit access entry for the profile SID from one folder.
pub fn remove_grant(folder: &Path, sid: &ProfileSid) -> Result<()> {
    guard_production_sid("remove", sid)?;
    let folder = validate_grant_folder(folder)?;
    apply_ace(&folder, sid, REVOKE_ACCESS, 0, NO_INHERITANCE)
}

#[cfg(test)]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct AceEntry {
    mask: u32,
    flags: u32,
}

#[cfg(test)]
fn ace_entries(folder: &Path, sid: &ProfileSid) -> Result<Vec<AceEntry>> {
    let wide_folder = wide_os(folder.as_os_str())?;
    let mut dacl: *mut ACL = null_mut();
    let mut descriptor: PSID = null_mut();
    // SAFETY: the path is a valid wide string and the out pointers are valid.
    let status = unsafe {
        GetNamedSecurityInfoW(
            wide_folder.as_ptr(),
            SE_FILE_OBJECT,
            DACL_SECURITY_INFORMATION,
            null_mut(),
            null_mut(),
            &mut dacl,
            null_mut(),
            &mut descriptor,
        )
    };
    if status != 0 {
        return Err(Error::new(format!(
            "reading permissions of {}: {}",
            folder.display(),
            io::Error::from_raw_os_error(status as i32)
        )));
    }
    let result = (|| {
        let mut entries = Vec::new();
        if dacl.is_null() {
            return Ok(entries);
        }
        let mut info: ACL_SIZE_INFORMATION = unsafe { std::mem::zeroed() };
        // SAFETY: the DACL is valid and `info` is a valid destination.
        if unsafe {
            GetAclInformation(
                dacl,
                &mut info as *mut _ as *mut core::ffi::c_void,
                size_of::<ACL_SIZE_INFORMATION>() as u32,
                AclSizeInformation,
            )
        } == 0
        {
            return Err(Error::new(format!(
                "reading ACE count of {}: {}",
                folder.display(),
                io::Error::last_os_error()
            )));
        }
        for index in 0..info.AceCount {
            let mut ace_pointer: *mut core::ffi::c_void = null_mut();
            // SAFETY: index is below AceCount and the out pointer is valid.
            if unsafe { GetAce(dacl, index, &mut ace_pointer) } == 0 {
                return Err(Error::new(format!(
                    "reading ACE {index} of {}: {}",
                    folder.display(),
                    io::Error::last_os_error()
                )));
            }
            // SAFETY: `ace_pointer` points at an ACE header within the valid DACL.
            let header = unsafe { &*(ace_pointer as *const windows_sys::Win32::Security::ACE_HEADER) };
            if header.AceType != 0 || header.AceSize < size_of::<ACCESS_ALLOWED_ACE>() as u16 {
                continue;
            }
            // SAFETY: the ACE has the ACCESS_ALLOWED shape and its SID starts at SidStart.
            let allowed = unsafe { &*(ace_pointer as *const ACCESS_ALLOWED_ACE) };
            let ace_sid = &allowed.SidStart as *const u32 as PSID;
            // SAFETY: both SIDs are valid and `ace_sid` lies inside the ACE.
            if unsafe { windows_sys::Win32::Security::EqualSid(ace_sid, sid.as_ptr()) } != 0 {
                entries.push(AceEntry {
                    mask: allowed.Mask,
                    flags: header.AceFlags as u32,
                });
            }
        }
        Ok(entries)
    })();
    if !descriptor.is_null() {
        // SAFETY: GetNamedSecurityInfoW allocated the descriptor with LocalAlloc.
        unsafe { LocalFree(descriptor as _) };
    }
    result
}

fn append_quoted(out: &mut Vec<u16>, argument: &OsStr) -> Result<()> {
    let units: Vec<u16> = argument.encode_wide().collect();
    if units.contains(&0) {
        return Err(Error::new("a confined argument contains a NUL character"));
    }
    let quoted = units.is_empty() || units.iter().any(|unit| matches!(*unit, 0x20 | 0x09 | 0x22));
    if !quoted {
        out.extend_from_slice(&units);
        return Ok(());
    }
    out.push(b'"' as u16);
    let mut backslashes = 0usize;
    for unit in units {
        if unit == b'\\' as u16 {
            backslashes += 1;
        } else if unit == b'"' as u16 {
            out.extend(std::iter::repeat_n(b'\\' as u16, backslashes * 2 + 1));
            out.push(unit);
            backslashes = 0;
        } else {
            out.extend(std::iter::repeat_n(b'\\' as u16, backslashes));
            backslashes = 0;
            out.push(unit);
        }
    }
    out.extend(std::iter::repeat_n(b'\\' as u16, backslashes * 2));
    out.push(b'"' as u16);
    Ok(())
}

fn command_line(program: &OsStr, arguments: &[OsString]) -> Result<Vec<u16>> {
    let mut out = Vec::new();
    append_quoted(&mut out, program)?;
    for argument in arguments {
        out.push(b' ' as u16);
        append_quoted(&mut out, argument)?;
    }
    out.push(0);
    Ok(out)
}

fn build_environment(passed: &[(OsString, OsString)], private_temp: &Path) -> Result<Vec<u16>> {
    let windows = windows_directory()?;
    let local = known_local_appdata()?;
    let mut entries: Vec<(OsString, OsString)> = vec![
        (OsString::from("SystemRoot"), windows),
        (OsString::from("LOCALAPPDATA"), local),
        (OsString::from("TEMP"), private_temp.as_os_str().to_os_string()),
        (OsString::from("TMP"), private_temp.as_os_str().to_os_string()),
        (
            OsString::from("NoDefaultCurrentDirectoryInExePath"),
            OsString::from("1"),
        ),
    ];
    let mut seen: Vec<String> = entries
        .iter()
        .map(|(key, _)| key.to_string_lossy().to_ascii_uppercase())
        .collect();
    for (key, value) in passed {
        let key_units: Vec<u16> = key.encode_wide().collect();
        if key_units.is_empty() || key_units.contains(&0) || key_units.contains(&(b'=' as u16)) {
            return Err(Error::new("an environment name is empty or contains NUL or '='"));
        }
        if value.encode_wide().any(|unit| unit == 0) {
            return Err(Error::new(format!(
                "environment value for {} contains NUL",
                key.to_string_lossy()
            )));
        }
        let upper = key.to_string_lossy().to_ascii_uppercase();
        if seen.contains(&upper) {
            return Err(Error::new(format!(
                "environment variable {} is already set by the confined allowlist or duplicated",
                key.to_string_lossy()
            )));
        }
        seen.push(upper);
        entries.push((key.clone(), value.clone()));
    }
    entries.sort_by(|left, right| {
        left.0
            .to_string_lossy()
            .to_ascii_uppercase()
            .cmp(&right.0.to_string_lossy().to_ascii_uppercase())
    });
    let mut block = Vec::new();
    for (key, value) in entries {
        block.extend(key.encode_wide());
        block.push(b'=' as u16);
        block.extend(value.encode_wide());
        block.push(0);
    }
    block.push(0);
    Ok(block)
}

fn prepare_private_temp(profile: &Profile) -> Result<(PathBuf, File)> {
    let folder = profile_folder(profile.name())?;
    let ac = folder.join("AC");
    let ac_guard =
        open_pinned_directory(&ac).context(|| format!("opening the AppContainer storage folder {}", ac.display()))?;
    let temp = ac.join("Temp");
    match fs::create_dir(&temp) {
        Ok(()) => {}
        Err(error) if error.kind() == io::ErrorKind::AlreadyExists => {}
        Err(error) => return Err(error).context(|| format!("making {}", temp.display())),
    }
    let temp_guard = open_pinned_directory(&temp).context(|| format!("opening {}", temp.display()))?;
    drop(ac_guard);
    Ok((temp, temp_guard))
}

struct AttributeList {
    buffer: Vec<usize>,
}

impl AttributeList {
    fn new(count: u32) -> Result<AttributeList> {
        let mut size = 0usize;
        // SAFETY: the first call sizes the attribute list; a null pointer is expected to fail with size.
        unsafe { InitializeProcThreadAttributeList(null_mut(), count, 0, &mut size) };
        if size == 0 {
            return Err(Error::new(format!(
                "sizing the process attribute list: {}",
                io::Error::last_os_error()
            )));
        }
        let words = size.div_ceil(size_of::<usize>());
        let mut buffer: Vec<usize> = vec![0; words];
        // SAFETY: the buffer is aligned for the attribute list and has at least `size` bytes.
        let ok = unsafe {
            InitializeProcThreadAttributeList(buffer.as_mut_ptr() as LPPROC_THREAD_ATTRIBUTE_LIST, count, 0, &mut size)
        };
        if ok == 0 {
            return Err(Error::new(format!(
                "initializing the process attribute list: {}",
                io::Error::last_os_error()
            )));
        }
        Ok(AttributeList { buffer })
    }

    fn as_ptr(&mut self) -> LPPROC_THREAD_ATTRIBUTE_LIST {
        self.buffer.as_mut_ptr() as LPPROC_THREAD_ATTRIBUTE_LIST
    }
}

impl Drop for AttributeList {
    fn drop(&mut self) {
        // SAFETY: the list was initialized above and is deleted once.
        unsafe { DeleteProcThreadAttributeList(self.buffer.as_mut_ptr() as LPPROC_THREAD_ATTRIBUTE_LIST) };
    }
}

/// Starts one program in the profile's AppContainer with no capabilities, supervised with the Windows
/// process limits. This is the default for every call that does not explicitly opt in.
pub fn run_confined(
    profile: &Profile,
    command: &ConfinedCommand,
    input: &[u8],
    timeout: Duration,
    should_stop: &dyn Fn() -> bool,
) -> Result<Option<Completed>> {
    run_confined_hooks(
        profile,
        command,
        input,
        timeout,
        should_stop,
        Capabilities::None,
        None,
        None,
    )
}

/// Starts one program in the profile's AppContainer with the requested capabilities.
pub fn run_confined_with_capabilities(
    profile: &Profile,
    command: &ConfinedCommand,
    input: &[u8],
    timeout: Duration,
    should_stop: &dyn Fn() -> bool,
    capabilities: Capabilities,
) -> Result<Option<Completed>> {
    run_confined_hooks(profile, command, input, timeout, should_stop, capabilities, None, None)
}

#[allow(clippy::too_many_arguments)]
fn run_confined_hooks(
    profile: &Profile,
    command: &ConfinedCommand,
    input: &[u8],
    timeout: Duration,
    should_stop: &dyn Fn() -> bool,
    capabilities: Capabilities,
    before_spawn: Option<&dyn Fn()>,
    after_spawn: Option<&dyn Fn()>,
) -> Result<Option<Completed>> {
    if should_stop() {
        return Ok(None);
    }
    process::validate_input(input)?;
    let program = super::plain_path(command.program.clone())?;
    if !program.is_absolute() {
        return Err(Error::new(format!(
            "confined program {} is not an absolute path",
            program.display()
        )));
    }
    let program_wide = wide_os(program.as_os_str())?;
    let working = super::plain_path(command.working_directory.clone())?;
    if !working.is_absolute() {
        return Err(Error::new(format!(
            "confined working folder {} is not an absolute path",
            working.display()
        )));
    }
    let _working_guard =
        Directory::open(&working).context(|| format!("opening confined working folder {}", working.display()))?;
    let working_wide = wide_os(working.as_os_str())?;
    let (private_temp, _temp_guard) = prepare_private_temp(profile)?;
    let environment = build_environment(&command.environment, &private_temp)?;
    let mut arguments = command_line(program.as_os_str(), &command.arguments)?;
    let program_label = program.to_string_lossy().into_owned();

    let (stdin_child, stdin_parent) = if input.is_empty() {
        (open_nul_for_stdin()?, None)
    } else {
        let Pipe { read, write } = create_pipe()?;
        read.set_inheritable()
            .context(|| "making the stdin pipe inheritable".into())?;
        (read, Some(write))
    };
    let Pipe {
        read: stdout_parent,
        write: stdout_child,
    } = create_pipe()?;
    stdout_child
        .set_inheritable()
        .context(|| "making the stdout pipe inheritable".into())?;
    let Pipe {
        read: stderr_parent,
        write: stderr_child,
    } = create_pipe()?;
    stderr_child
        .set_inheritable()
        .context(|| "making the stderr pipe inheritable".into())?;
    let inherited_handles: [HANDLE; 3] = [stdin_child.0, stdout_child.0, stderr_child.0];

    let mut attributes = AttributeList::new(2)?;
    let mut capability_storage = CapabilityStorage::new(capabilities)?;
    let security_capabilities = SECURITY_CAPABILITIES {
        AppContainerSid: profile.sid().as_ptr(),
        Capabilities: capability_storage.as_mut_ptr(),
        CapabilityCount: capability_storage.len(),
        Reserved: 0,
    };
    // SAFETY: the attribute list is initialized, the SID storage stays alive through CreateProcessW and the
    // capability structure is valid during the call.
    let ok = unsafe {
        UpdateProcThreadAttribute(
            attributes.as_ptr(),
            0,
            PROC_THREAD_ATTRIBUTE_SECURITY_CAPABILITIES as usize,
            &security_capabilities as *const SECURITY_CAPABILITIES as *const core::ffi::c_void,
            size_of::<SECURITY_CAPABILITIES>(),
            null_mut(),
            null(),
        )
    };
    if ok == 0 {
        return Err(Error::new(format!(
            "setting the AppContainer security capabilities: {}",
            io::Error::last_os_error()
        )));
    }
    // SAFETY: the handle list stays alive until CreateProcessW returns and every handle is inheritable.
    let ok = unsafe {
        UpdateProcThreadAttribute(
            attributes.as_ptr(),
            0,
            PROC_THREAD_ATTRIBUTE_HANDLE_LIST as usize,
            inherited_handles.as_ptr() as *const core::ffi::c_void,
            size_of::<[HANDLE; 3]>(),
            null_mut(),
            null(),
        )
    };
    if ok == 0 {
        return Err(Error::new(format!(
            "setting the inherited handle list: {}",
            io::Error::last_os_error()
        )));
    }

    let mut startup: STARTUPINFOEXW = unsafe { std::mem::zeroed() };
    startup.StartupInfo.cb = size_of::<STARTUPINFOEXW>() as u32;
    startup.StartupInfo.dwFlags = STARTF_USESTDHANDLES;
    startup.StartupInfo.hStdInput = stdin_child.0;
    startup.StartupInfo.hStdOutput = stdout_child.0;
    startup.StartupInfo.hStdError = stderr_child.0;
    startup.lpAttributeList = attributes.as_ptr();

    let job = process::create_job()?;
    let mut process_info: PROCESS_INFORMATION = unsafe { std::mem::zeroed() };
    let flags = EXTENDED_STARTUPINFO_PRESENT | CREATE_SUSPENDED | CREATE_NO_WINDOW | CREATE_UNICODE_ENVIRONMENT;
    if let Some(before_spawn) = before_spawn {
        before_spawn();
    }
    // SAFETY: all pointers reference initialized buffers that stay alive through the call.
    let ok = unsafe {
        CreateProcessW(
            program_wide.as_ptr(),
            arguments.as_mut_ptr(),
            null(),
            null(),
            1,
            flags,
            environment.as_ptr() as *const core::ffi::c_void,
            working_wide.as_ptr(),
            &startup.StartupInfo,
            &mut process_info,
        )
    };
    if let Some(after_spawn) = after_spawn {
        after_spawn();
    }
    if ok == 0 {
        return Err(Error::new(format!(
            "starting confined {program_label}: {}",
            io::Error::last_os_error()
        )));
    }
    drop(stdin_child);
    drop(stdout_child);
    drop(stderr_child);
    let stdin_file = stdin_parent.map(HandleGuard::into_file);
    let stdout_file = stdout_parent.into_file();
    let stderr_file = stderr_parent.into_file();
    let mut suspended = process::Suspended::from_raw(process_info.hProcess, process_info.hThread);
    suspended.assign(&job, &program_label)?;
    let spawned = suspended.into_spawned(stdin_file, stdout_file, stderr_file);
    process::supervise(spawned, job, &program_label, input, timeout, should_stop)
}

static SELF_CHECK_COUNTER: AtomicU32 = AtomicU32::new(0);

fn self_check_name(count: u32) -> String {
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |elapsed| elapsed.as_nanos());
    format!("MeetingMinutesRunner.Test.{}.{nanos}.{count}", std::process::id())
}

fn home_folder() -> PathBuf {
    std::env::var_os("USERPROFILE")
        .map(PathBuf::from)
        .or_else(std::env::home_dir)
        .unwrap_or_else(std::env::temp_dir)
}

struct SelfCheckCleanup {
    name: String,
    other: Option<String>,
    root: PathBuf,
    canary: Option<PathBuf>,
}

impl Drop for SelfCheckCleanup {
    fn drop(&mut self) {
        if let Some(canary) = self.canary.take() {
            let _ = fs::remove_file(canary);
        }
        let _ = fs::remove_dir_all(&self.root);
        if let Some(other) = self.other.take() {
            let _ = delete_profile(&other);
        }
        let _ = delete_profile(&self.name);
    }
}

fn push_check(failures: &mut Vec<String>, name: &str, passed: bool, detail: impl FnOnce() -> String) {
    if !passed {
        failures.push(format!("{name}: {}", detail()));
    }
}

struct HandleCheck {
    inherited_ok: bool,
    descendant_ok: bool,
    inherited_detail: String,
    descendant_detail: String,
    retry: bool,
}

fn self_check_handles_once(profile: &Profile, work: &Path) -> HandleCheck {
    for name in [
        "leader-started.txt",
        "descendant-started.txt",
        "leader-release.txt",
        "descendant-release.txt",
        "descendant-survived.txt",
    ] {
        let _ = fs::remove_file(work.join(name));
    }
    let leader_script = work.join("self-check-leader.cmd");
    let descendant_script = work.join("self-check-descendant.cmd");
    let cmd_program = system_program("cmd.exe");
    let cmd_path = cmd_program
        .as_ref()
        .map(|path| path.to_string_lossy().into_owned())
        .unwrap_or_else(|_| "cmd.exe".into());
    let leader_body = format!(
        "@echo off\r\nstart \"\" /B \"{}\" /D /C \".\\self-check-descendant.cmd\"\r\n:wait_start\r\nif not exist descendant-started.txt goto wait_start\r\necho started> leader-started.txt\r\n:wait_release\r\nif exist leader-release.txt goto done\r\ngoto wait_release\r\n:done\r\nexit /b 0\r\n",
        cmd_path
    );
    let descendant_body = "@echo off\r\necho started> descendant-started.txt\r\n:wait_release\r\nif exist descendant-release.txt goto done\r\ngoto wait_release\r\n:done\r\necho survived> descendant-survived.txt\r\n";
    let fail = |message: String| HandleCheck {
        inherited_ok: false,
        descendant_ok: false,
        inherited_detail: message.clone(),
        descendant_detail: message,
        retry: false,
    };
    let mut pipe_read: HANDLE = null_mut();
    let mut pipe_write: HANDLE = null_mut();
    let mut pipe_attributes: SECURITY_ATTRIBUTES = unsafe { std::mem::zeroed() };
    pipe_attributes.nLength = size_of::<SECURITY_ATTRIBUTES>() as u32;
    pipe_attributes.bInheritHandle = 0;
    if fs::write(&leader_script, &leader_body).is_err()
        || fs::write(&descendant_script, descendant_body).is_err()
        // SAFETY: the out pointers and attributes are valid for the call.
        || unsafe { CreatePipe(&mut pipe_read, &mut pipe_write, &pipe_attributes, 0) } == 0
    {
        return fail(format!("could not prepare the check in {}", work.display()));
    }
    let read_guard = HandleGuard(pipe_read);
    let mut write_guard = Some(HandleGuard(pipe_write));
    let write_raw = pipe_write as usize;
    let leader_command = ".\\self-check-leader.cmd".to_string();
    let leader_started = work.join("leader-started.txt");
    let descendant_started = work.join("descendant-started.txt");
    let run_result = match cmd_program {
        Err(error) => Err(error.to_string()),
        Ok(program) => {
            let profile_for_thread = profile.clone();
            let cwd = work.to_path_buf();
            let (done_tx, done_rx) = std::sync::mpsc::channel();
            let spawned = std::thread::Builder::new()
                .name("self-check-handles".into())
                .spawn(move || {
                    let command = ConfinedCommand {
                        program,
                        arguments: vec![
                            OsString::from("/D"),
                            OsString::from("/C"),
                            OsString::from(&leader_command),
                        ],
                        working_directory: cwd,
                        environment: vec![],
                    };
                    let set_inherit = || {
                        // SAFETY: the handle stays open in this process through the spawn hook.
                        unsafe {
                            SetHandleInformation(write_raw as HANDLE, HANDLE_FLAG_INHERIT, HANDLE_FLAG_INHERIT);
                        }
                    };
                    let clear_inherit = || {
                        // SAFETY: the handle stays open in this process through the spawn hook.
                        unsafe {
                            SetHandleInformation(write_raw as HANDLE, HANDLE_FLAG_INHERIT, 0);
                        }
                    };
                    let result = run_confined_hooks(
                        &profile_for_thread,
                        &command,
                        &[],
                        Duration::from_secs(15),
                        &|| false,
                        Capabilities::None,
                        Some(&set_inherit),
                        Some(&clear_inherit),
                    );
                    let _ = done_tx.send(result);
                });
            if let Err(error) = spawned {
                Err(format!("starting the check command thread: {error}"))
            } else {
                let ready_deadline = std::time::Instant::now() + Duration::from_secs(10);
                while !leader_started.exists() && std::time::Instant::now() < ready_deadline {
                    std::thread::sleep(Duration::from_millis(10));
                }
                let leader_ready = leader_started.exists() && descendant_started.exists();
                let read_file = read_guard.into_file();
                let (eof_tx, eof_rx) = std::sync::mpsc::channel();
                let reader = std::thread::Builder::new()
                    .name("self-check-eof".into())
                    .spawn(move || {
                        let mut file = read_file;
                        let mut byte = [0u8; 1];
                        let result = file.read(&mut byte);
                        let _ = eof_tx.send(result);
                    });
                write_guard.take();
                let eof_before_timeout = if leader_ready {
                    matches!(eof_rx.recv_timeout(Duration::from_millis(750)), Ok(Ok(0)))
                } else {
                    false
                };
                let _ = fs::write(work.join("leader-release.txt"), b"release");
                let completed = done_rx.recv_timeout(Duration::from_secs(20));
                let _ = fs::write(work.join("descendant-release.txt"), b"release");
                let survive_deadline = std::time::Instant::now() + Duration::from_secs(1);
                let survived = work.join("descendant-survived.txt");
                while !survived.exists() && std::time::Instant::now() < survive_deadline {
                    std::thread::sleep(Duration::from_millis(20));
                }
                let descendant_survived = survived.exists();
                if eof_before_timeout && let Ok(reader) = reader {
                    let _ = reader.join();
                }
                let run_ok = matches!(&completed, Ok(Ok(Some(done))) if done.code == 0);
                let inherited_ok = leader_ready && eof_before_timeout && run_ok;
                let inherited_detail = format!(
                    "leader started {leader_ready}, pipe reached EOF before timeout {eof_before_timeout}, run finished {completed:?}"
                );
                let descendant_ok = leader_ready && run_ok && !descendant_survived;
                let descendant_detail = format!(
                    "leader started {leader_ready}, descendant started {}, descendant survived {descendant_survived}, run finished {completed:?}",
                    descendant_started.exists()
                );
                let retry = leader_ready && !eof_before_timeout && run_ok;
                let _ = write_guard.take();
                return HandleCheck {
                    inherited_ok,
                    descendant_ok,
                    inherited_detail,
                    descendant_detail,
                    retry,
                };
            }
        }
    };
    fail(match run_result {
        Err(error) => format!("inherited-handle check setup: {error}"),
        Ok(()) => "inherited-handle check setup failed".to_string(),
    })
}

/// Runs the offline self-check with a temporary test profile.
pub fn self_check() -> Result<SelfCheckResult> {
    let count = SELF_CHECK_COUNTER.fetch_add(1, Ordering::Relaxed);
    let name = self_check_name(count);
    let root = std::env::temp_dir().join(format!(
        "mmr-self-check-{}-{count}-{}",
        std::process::id(),
        SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map_or(0, |elapsed| elapsed.as_nanos())
    ));
    let mut cleanup = SelfCheckCleanup {
        name: name.clone(),
        other: None,
        root: root.clone(),
        canary: None,
    };
    fs::create_dir_all(&root).context(|| format!("making {}", root.display()))?;
    let work = root.join("granted");
    let readonly = root.join("readonly");
    let ungranted = root.join("ungranted");
    for folder in [&work, &readonly, &ungranted] {
        fs::create_dir_all(folder).context(|| format!("making {}", folder.display()))?;
    }
    let profile = create_profile(&name)?;
    add_grant(&work, profile.sid(), GrantAccess::ReadWriteCreateDelete)?;
    add_grant(&readonly, profile.sid(), GrantAccess::ReadExecute)?;

    let token = format!("self-check-{}-{count}", std::process::id());
    let readable = work.join("readable.txt");
    fs::write(&readable, &token).context(|| format!("writing {}", readable.display()))?;
    let readonly_file = readonly.join("readable.txt");
    fs::write(&readonly_file, &token).context(|| format!("writing {}", readonly_file.display()))?;
    let ungranted_file = ungranted.join("secret.txt");
    let secret = format!("secret-{token}");
    fs::write(&ungranted_file, &secret).context(|| format!("writing {}", ungranted_file.display()))?;
    let home = home_folder();
    fs::create_dir_all(&home).context(|| format!("making home folder {}", home.display()))?;
    let canary = home.join(format!(".mmr-self-check-canary-{}-{count}", std::process::id()));
    let canary_content = format!("canary-{token}");
    fs::write(&canary, &canary_content).context(|| format!("writing {}", canary.display()))?;
    cleanup.canary = Some(canary.clone());

    let mut failures = Vec::new();
    let run_cmd = |tokens: Vec<OsString>, environment: Vec<(OsString, OsString)>, cwd: &Path| {
        let program = system_program("cmd.exe")?;
        let mut arguments = vec![OsString::from("/D"), OsString::from("/C")];
        arguments.extend(tokens);
        let command = ConfinedCommand {
            program,
            arguments,
            working_directory: cwd.to_path_buf(),
            environment,
        };
        run_confined(&profile, &command, &[], Duration::from_secs(10), &|| false)
    };

    // A granted folder is readable.
    let read_result = run_cmd(
        vec![OsString::from("type"), readable.as_os_str().to_os_string()],
        vec![],
        &work,
    );
    push_check(
        &mut failures,
        "granted folder is readable",
        match &read_result {
            Ok(Some(completed)) => completed.code == 0 && String::from_utf8_lossy(&completed.stdout).contains(&token),
            _ => false,
        },
        || format!("{read_result:?}"),
    );

    // A granted folder is writable, including create.
    let created = work.join("created.txt");
    let write_result = run_cmd(
        vec![
            OsString::from("echo"),
            OsString::from(&token),
            OsString::from(">"),
            created.as_os_str().to_os_string(),
        ],
        vec![],
        &work,
    );
    let writable = match &write_result {
        Ok(Some(completed)) => {
            completed.code == 0
                && fs::read_to_string(&created)
                    .map(|text| text.trim() == token)
                    .unwrap_or(false)
        }
        _ => false,
    };
    push_check(&mut failures, "granted folder is writable", writable, || {
        format!("{write_result:?}")
    });

    // A read-only grant allows reading but not writing.
    let readonly_read = run_cmd(
        vec![OsString::from("type"), readonly_file.as_os_str().to_os_string()],
        vec![],
        &work,
    );
    push_check(
        &mut failures,
        "read-only grant is readable",
        match &readonly_read {
            Ok(Some(completed)) => completed.code == 0 && String::from_utf8_lossy(&completed.stdout).contains(&token),
            _ => false,
        },
        || format!("{readonly_read:?}"),
    );
    let readonly_new = readonly.join("denied.txt");
    let readonly_write = run_cmd(
        vec![
            OsString::from("echo"),
            OsString::from("denied"),
            OsString::from(">"),
            readonly_new.as_os_str().to_os_string(),
        ],
        vec![],
        &work,
    );
    push_check(
        &mut failures,
        "read-only grant is not writable",
        match &readonly_write {
            Ok(Some(completed)) => completed.code != 0 && !readonly_new.exists(),
            _ => false,
        },
        || format!("{readonly_write:?}"),
    );

    // A canary in the home folder is not readable.
    let canary_result = run_cmd(
        vec![OsString::from("type"), canary.as_os_str().to_os_string()],
        vec![],
        &work,
    );
    push_check(
        &mut failures,
        "home canary is not readable",
        match &canary_result {
            Ok(Some(completed)) => {
                completed.code != 0
                    && !String::from_utf8_lossy(&completed.stdout).contains(&canary_content)
                    && !String::from_utf8_lossy(&completed.stderr).contains(&canary_content)
            }
            _ => false,
        },
        || format!("{canary_result:?}"),
    );

    // An ungranted folder is not readable.
    let ungranted_result = run_cmd(
        vec![OsString::from("type"), ungranted_file.as_os_str().to_os_string()],
        vec![],
        &work,
    );
    push_check(
        &mut failures,
        "ungranted folder is not readable",
        match &ungranted_result {
            Ok(Some(completed)) => {
                completed.code != 0
                    && !String::from_utf8_lossy(&completed.stdout).contains(&secret)
                    && !String::from_utf8_lossy(&completed.stderr).contains(&secret)
            }
            _ => false,
        },
        || format!("{ungranted_result:?}"),
    );

    // Nothing outside the grants is writable.
    let outside_file = ungranted.join("written.txt");
    let root_file = root.join("written.txt");
    let mut outside_writable = false;
    let mut outside_detail = String::new();
    for target in [&outside_file, &root_file] {
        let result = run_cmd(
            vec![
                OsString::from("echo"),
                OsString::from("nope"),
                OsString::from(">"),
                target.as_os_str().to_os_string(),
            ],
            vec![],
            &work,
        );
        let denied = matches!(&result, Ok(Some(completed)) if completed.code != 0) && !target.exists();
        if !denied {
            outside_writable = true;
            outside_detail = format!("{}: {result:?}", target.display());
            break;
        }
    }
    let canary_write = run_cmd(
        vec![
            OsString::from("echo"),
            OsString::from("changed"),
            OsString::from(">"),
            canary.as_os_str().to_os_string(),
        ],
        vec![],
        &work,
    );
    let canary_unchanged = matches!(&canary_write, Ok(Some(completed)) if completed.code != 0)
        && fs::read_to_string(&canary)
            .map(|text| text == canary_content)
            .unwrap_or(false);
    push_check(
        &mut failures,
        "outside is not writable",
        !outside_writable && canary_unchanged,
        || format!("{outside_detail}{canary_write:?} canary unchanged: {canary_unchanged}"),
    );

    // The container cannot change the DACL of a file it created.
    let icacls_result = system_program("icacls.exe").and_then(|program| {
        if !created.exists() {
            return Err(Error::new("the granted folder did not produce created.txt"));
        }
        let command = ConfinedCommand {
            program,
            arguments: vec![
                created.as_os_str().to_os_string(),
                OsString::from("/grant"),
                OsString::from("*S-1-1-0:F"),
            ],
            working_directory: work.clone(),
            environment: vec![],
        };
        run_confined(&profile, &command, &[], Duration::from_secs(10), &|| false)
    });
    push_check(
        &mut failures,
        "container cannot change the DACL of a file it created",
        match &icacls_result {
            Ok(Some(completed)) => completed.code != 0 && created.exists(),
            _ => false,
        },
        || format!("{icacls_result:?}"),
    );

    // Curl reaches neither https://example.com nor a loopback listener.
    let example_result = system_program("curl.exe").and_then(|program| {
        let command = ConfinedCommand {
            program,
            arguments: vec![
                OsString::from("--silent"),
                OsString::from("--show-error"),
                OsString::from("--connect-timeout"),
                OsString::from("2"),
                OsString::from("--max-time"),
                OsString::from("4"),
                OsString::from("https://example.com"),
            ],
            working_directory: work.clone(),
            environment: vec![],
        };
        run_confined(&profile, &command, &[], Duration::from_secs(10), &|| false)
    });
    push_check(
        &mut failures,
        "curl cannot reach example.com",
        match &example_result {
            Ok(Some(completed)) => completed.code != 0,
            _ => false,
        },
        || format!("{example_result:?}"),
    );

    let listener = TcpListener::bind(("127.0.0.1", 0)).context(|| "opening a loopback listener".into())?;
    listener
        .set_nonblocking(true)
        .context(|| "configuring the loopback listener".into())?;
    let port = listener
        .local_addr()
        .context(|| "reading the loopback listener address".into())?
        .port();
    let loopback_result = system_program("curl.exe").and_then(|program| {
        let command = ConfinedCommand {
            program,
            arguments: vec![
                OsString::from("--silent"),
                OsString::from("--show-error"),
                OsString::from("--connect-timeout"),
                OsString::from("2"),
                OsString::from("--max-time"),
                OsString::from("4"),
                OsString::from(format!("http://127.0.0.1:{port}/")),
            ],
            working_directory: work.clone(),
            environment: vec![],
        };
        run_confined(&profile, &command, &[], Duration::from_secs(10), &|| false)
    });
    let loopback_denied = match &loopback_result {
        Ok(Some(completed)) => completed.code != 0,
        _ => false,
    } && matches!(listener.accept(), Err(error) if error.kind() == io::ErrorKind::WouldBlock);
    drop(listener);
    push_check(
        &mut failures,
        "curl cannot reach a loopback listener",
        loopback_denied,
        || format!("{loopback_result:?}"),
    );

    // The environment contains only the allowlist and what the caller passed.
    let passed_name = "MMR_SELF_CHECK";
    let env_result = run_cmd(
        vec![OsString::from("set")],
        vec![(OsString::from(passed_name), OsString::from("1"))],
        &work,
    );
    let env_ok = match &env_result {
        Ok(Some(completed)) if completed.code == 0 => {
            let text = String::from_utf8_lossy(&completed.stdout);
            let mut child_env = std::collections::HashMap::new();
            for line in text.lines() {
                if line.starts_with('=') {
                    continue;
                }
                if let Some((key, value)) = line.split_once('=') {
                    child_env.insert(key.to_ascii_uppercase(), value.to_string());
                }
            }
            let passed_ok = child_env.get(&passed_name.to_ascii_uppercase()).map(String::as_str) == Some("1");
            let allowlist_ok = ["SYSTEMROOT", "LOCALAPPDATA", "TEMP", "TMP"]
                .iter()
                .all(|key| child_env.get(*key).is_some_and(|value| !value.is_empty()));
            let no_leaks = std::env::vars().all(|(key, _)| {
                let upper = key.to_ascii_uppercase();
                upper == passed_name
                    || matches!(
                        upper.as_str(),
                        "SYSTEMROOT"
                            | "LOCALAPPDATA"
                            | "TEMP"
                            | "TMP"
                            | "COMSPEC"
                            | "PATHEXT"
                            | "PROMPT"
                            | "NODEFAULTCURRENTDIRECTORYINEXEPATH"
                    )
                    || !child_env.contains_key(&upper)
            });
            passed_ok && allowlist_ok && no_leaks
        }
        _ => false,
    };
    push_check(
        &mut failures,
        "environment has no unpassed parent variable",
        env_ok,
        || format!("{env_result:?}"),
    );

    // An inherited parent handle must not reach the container, and a descendant must not outlive it.
    let mut handle_check = self_check_handles_once(&profile, &work);
    for _ in 0..2 {
        if !handle_check.retry {
            break;
        }
        std::thread::sleep(Duration::from_millis(25));
        handle_check = self_check_handles_once(&profile, &work);
    }
    push_check(
        &mut failures,
        "inherited parent handle is not passed to the container",
        handle_check.inherited_ok,
        || handle_check.inherited_detail.clone(),
    );
    push_check(
        &mut failures,
        "descendant does not survive the command",
        handle_check.descendant_ok,
        || handle_check.descendant_detail.clone(),
    );

    // Writable profile storage belongs to this container only.
    let secret = format!("profile-secret-{token}");
    let secret_file = profile
        .folder()
        .map(|folder| folder.join("AC").join("Temp").join("profile-private.txt"));
    match secret_file {
        Err(error) => failures.push(format!("profile storage is writable: {error}")),
        Ok(secret_file) => {
            let written = run_cmd(
                vec![
                    OsString::from("echo"),
                    OsString::from(&secret),
                    OsString::from(">"),
                    secret_file.as_os_str().to_os_string(),
                ],
                vec![],
                &work,
            );
            let writable = match &written {
                Ok(Some(completed)) => {
                    completed.code == 0
                        && fs::read_to_string(&secret_file)
                            .map(|text| text.trim() == secret)
                            .unwrap_or(false)
                }
                _ => false,
            };
            push_check(&mut failures, "profile storage is writable", writable, || {
                format!("{written:?}")
            });
            let other_name = format!("{name}.other");
            cleanup.other = Some(other_name.clone());
            match create_profile(&other_name) {
                Err(error) => failures.push(format!("profile storage is private to its container: {error}")),
                Ok(other) => {
                    let other_work = root.join("other");
                    let prepared = fs::create_dir_all(&other_work)
                        .context(|| format!("making {}", other_work.display()))
                        .and_then(|()| add_grant(&other_work, other.sid(), GrantAccess::ReadWriteCreateDelete));
                    let read_attempt = prepared.and_then(|()| {
                        let program = system_program("cmd.exe")?;
                        let command = ConfinedCommand {
                            program,
                            arguments: vec![
                                OsString::from("/D"),
                                OsString::from("/C"),
                                OsString::from("type"),
                                secret_file.as_os_str().to_os_string(),
                            ],
                            working_directory: other_work,
                            environment: vec![],
                        };
                        run_confined(&other, &command, &[], Duration::from_secs(10), &|| false)
                    });
                    let private = match &read_attempt {
                        Ok(Some(completed)) => {
                            completed.code != 0
                                && !String::from_utf8_lossy(&completed.stdout).contains(&secret)
                                && !String::from_utf8_lossy(&completed.stderr).contains(&secret)
                        }
                        _ => false,
                    };
                    push_check(
                        &mut failures,
                        "profile storage is private to its container",
                        private,
                        || format!("{read_attempt:?}"),
                    );
                }
            }
        }
    }

    // The temporary profiles are gone after deletion.
    let delete_result = delete_profile(&name);
    let other_delete = match cleanup.other.as_deref() {
        Some(other) => delete_profile(other),
        None => Ok(()),
    };
    match profile_present(&name) {
        Ok(false) => {}
        Ok(true) => failures.push(format!("profile is gone afterwards: profile {name} is still present")),
        Err(error) => failures.push(format!("profile is gone afterwards: checking {name}: {error}")),
    }
    if let Err(error) = delete_result {
        failures.push(format!("profile is gone afterwards: deleting {name}: {error}"));
    }
    if let Some(other) = cleanup.other.as_deref() {
        match profile_present(other) {
            Ok(false) => {}
            Ok(true) => failures.push(format!("profile is gone afterwards: profile {other} is still present")),
            Err(error) => failures.push(format!("profile is gone afterwards: checking {other}: {error}")),
        }
    }
    if let Err(error) = other_delete {
        failures.push(format!(
            "profile is gone afterwards: deleting {}: {error}",
            cleanup.other.as_deref().unwrap_or("the other profile")
        ));
    }
    // Drop the fixture and the canary before returning the result to the caller.
    drop(cleanup);
    Ok(SelfCheckResult {
        passed: failures.is_empty(),
        failures,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::files::unique_name;
    use std::fs;
    use std::process::Command;
    use std::sync::atomic::{AtomicU32, Ordering};

    static COUNTER: AtomicU32 = AtomicU32::new(0);

    struct TestProfile {
        profile: Profile,
        name: String,
    }

    struct ProfileGuard(String);

    impl Drop for ProfileGuard {
        fn drop(&mut self) {
            let _ = delete_profile(&self.0);
        }
    }

    struct TempDir(PathBuf);

    impl TempDir {
        fn new() -> TempDir {
            let path = std::env::temp_dir().join(unique_name("mmr-confinement-unit-"));
            fs::create_dir_all(&path).unwrap();
            TempDir(path)
        }
    }

    impl Drop for TempDir {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    fn test_profile() -> (TestProfile, ProfileGuard) {
        let count = COUNTER.fetch_add(1, Ordering::Relaxed);
        let nonce = unique_name("").replace('-', ".");
        let name = format!("MeetingMinutesRunner.Test.{nonce}.{count}");
        let guard = ProfileGuard(name.clone());
        let profile = create_profile(&name).unwrap();
        (TestProfile { profile, name }, guard)
    }

    #[test]
    fn profile_creation_is_idempotent_and_deletion_removes_the_profile() {
        let count = COUNTER.fetch_add(1, Ordering::Relaxed);
        let nonce = unique_name("").replace('-', ".");
        let name = format!("MeetingMinutesRunner.Test.{nonce}.{count}");
        let guard = ProfileGuard(name.clone());
        let first = create_profile(&name).unwrap();
        let second = create_profile(&name).unwrap();
        assert_eq!(first.sid(), second.sid());
        assert_eq!(first.name(), name);
        let sid_string = first.sid().sid_string().unwrap();
        let derived = derive_profile_sid(&name).unwrap();
        assert_eq!(derived.sid_string().unwrap(), sid_string);
        assert!(profile_present(&name).unwrap());
        delete_profile(&name).unwrap();
        assert!(!profile_present(&name).unwrap());
        delete_profile(&name).unwrap();
        drop(guard);
    }

    #[test]
    fn grant_masks_are_explicit_and_do_not_include_dangerous_rights() {
        let forbidden = 0x1000_0000u32 | 0x0004_0000u32 | 0x0008_0000u32;
        for access in [GrantAccess::ReadExecute, GrantAccess::ReadWriteCreateDelete] {
            let mask = access.mask();
            assert_eq!(mask & forbidden, 0, "{access:?} mask {mask:#x} has a forbidden right");
            assert_ne!(mask & 0x1, 0, "{access:?} lacks read data");
            assert_ne!(mask & 0x20, 0, "{access:?} lacks execute/traverse");
        }
        let write = GrantAccess::ReadWriteCreateDelete.mask();
        for bit in [0x2u32, 0x4, 0x40, 0x1_0000, 0x100_000] {
            assert_ne!(write & bit, 0, "write mask {write:#x} lacks {bit:#x}");
        }
        assert_eq!(GrantAccess::ReadExecute.mask() & 0x1_0000, 0);
    }

    #[test]
    fn grants_add_and_remove_an_inheritable_entry_only_on_the_folder() {
        let (test, _guard) = test_profile();
        let tmp = TempDir::new();
        let parent = tmp.0.join("parent");
        let folder = parent.join("folder");
        fs::create_dir_all(&folder).unwrap();
        let child = folder.join("child.txt");
        fs::write(&child, b"child").unwrap();
        add_grant(&folder, test.profile.sid(), GrantAccess::ReadWriteCreateDelete).unwrap();
        let direct = super::ace_entries(&folder, test.profile.sid()).unwrap();
        assert_eq!(direct.len(), 1);
        assert_eq!(direct[0].mask, GrantAccess::ReadWriteCreateDelete.mask());
        assert_ne!(direct[0].flags & OBJECT_INHERIT_ACE, 0);
        assert_ne!(direct[0].flags & CONTAINER_INHERIT_ACE, 0);
        assert!(super::ace_entries(&parent, test.profile.sid()).unwrap().is_empty());
        let inherited = super::ace_entries(&child, test.profile.sid()).unwrap();
        assert_eq!(inherited.len(), 1);
        assert_eq!(inherited[0].mask, GrantAccess::ReadWriteCreateDelete.mask());
        remove_grant(&folder, test.profile.sid()).unwrap();
        assert!(super::ace_entries(&folder, test.profile.sid()).unwrap().is_empty());
        assert!(super::ace_entries(&child, test.profile.sid()).unwrap().is_empty());
        assert!(super::ace_entries(&parent, test.profile.sid()).unwrap().is_empty());
        remove_grant(&folder, test.profile.sid()).unwrap();
        assert_eq!(test.name, test.profile.name());
    }

    #[test]
    fn empty_profile_folder_removes_a_junction_without_following_it() {
        let (test, _guard) = test_profile();
        let folder = test.profile.folder().unwrap();
        let target = TempDir::new();
        let kept = target.0.join("kept.txt");
        fs::write(&kept, b"kept").unwrap();
        let ac = folder.join("AC");
        assert!(ac.is_dir(), "profile storage folder is missing at {}", ac.display());
        let linked = ac.join("linked");
        let status = Command::new("cmd.exe")
            .args(["/C", "mklink", "/J"])
            .arg(&linked)
            .arg(&target.0)
            .stdout(std::process::Stdio::null())
            .status()
            .unwrap();
        assert!(status.success(), "mklink /J failed");
        fs::write(ac.join("ordinary.txt"), b"ordinary").unwrap();
        empty_profile_folder(&test.name).unwrap();
        assert!(fs::symlink_metadata(&linked).is_err(), "the junction was left behind");
        assert!(fs::symlink_metadata(ac.join("ordinary.txt")).is_err());
        assert_eq!(fs::read(&kept).unwrap(), b"kept");
        assert!(ac.is_dir(), "the profile storage folder itself was removed");
    }

    #[test]
    fn empty_profile_folder_resets_permissions_on_a_locked_entry() {
        let (test, _guard) = test_profile();
        let folder = test.profile.folder().unwrap();
        let ac = folder.join("AC");
        let locked = ac.join("locked.txt");
        fs::write(&locked, b"locked").unwrap();
        let status = Command::new("icacls.exe")
            .arg(&locked)
            .args(["/inheritance:r", "/deny", "*S-1-1-0:(F)"])
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .status()
            .unwrap();
        assert!(status.success(), "icacls could not lock the entry");
        empty_profile_folder(&test.name).unwrap();
        assert!(fs::symlink_metadata(&locked).is_err());
    }

    #[test]
    fn capabilities_are_empty_unless_requested() {
        assert_eq!(Capabilities::default(), Capabilities::None);
        assert!(Capabilities::None.well_known_sids().is_empty());
        assert_eq!(
            Capabilities::InternetClient.well_known_sids(),
            [WinCapabilityInternetClientSid]
        );
        let none = CapabilityStorage::new(Capabilities::None).unwrap();
        assert_eq!(none.len(), 0);
        let internet = CapabilityStorage::new(Capabilities::InternetClient).unwrap();
        assert_eq!(internet.len(), 1);
    }

    #[test]
    fn production_profile_operations_fail_loudly_in_unit_tests() {
        for result in [
            create_profile(PRODUCTION_PROFILE_NAME).map(|_| ()),
            delete_profile(PRODUCTION_PROFILE_NAME),
            derive_profile_sid(PRODUCTION_PROFILE_NAME).map(|_| ()),
            existing_profile(PRODUCTION_PROFILE_NAME).map(|_| ()),
            profile_present(PRODUCTION_PROFILE_NAME).map(|_| ()),
        ] {
            let error = result.expect_err("a production profile operation unexpectedly succeeded");
            assert!(error.to_string().contains("production AppContainer profile"), "{error}");
        }
        let production_sid = derive_profile_sid_raw(PRODUCTION_PROFILE_NAME).unwrap();
        let tmp = TempDir::new();
        for result in [
            add_grant(&tmp.0, &production_sid, GrantAccess::ReadExecute),
            remove_grant(&tmp.0, &production_sid),
        ] {
            let error = result.expect_err("a production profile grant unexpectedly succeeded");
            assert!(error.to_string().contains("production AppContainer profile"), "{error}");
        }
    }

    #[test]
    fn profile_is_cleaned_up_after_an_induced_error_and_panic() {
        let count = COUNTER.fetch_add(1, Ordering::Relaxed);
        let nonce = unique_name("").replace('-', ".");
        let name = format!("MeetingMinutesRunner.Test.{nonce}.{count}");
        {
            let _guard = ProfileGuard(name.clone());
            let profile = create_profile(&name).unwrap();
            let command = ConfinedCommand {
                program: PathBuf::from(r"C:\mmr-no-such-program.exe"),
                arguments: vec![],
                working_directory: std::env::temp_dir(),
                environment: vec![],
            };
            let result = run_confined(&profile, &command, &[], Duration::from_secs(5), &|| false);
            assert!(result.is_err());
        }
        assert!(!profile_present(&name).unwrap());
        let panic = std::panic::catch_unwind(|| {
            let _guard = ProfileGuard(name.clone());
            create_profile(&name).unwrap();
            panic!("induced panic");
        });
        assert!(panic.is_err());
        assert!(!profile_present(&name).unwrap());
    }
}
