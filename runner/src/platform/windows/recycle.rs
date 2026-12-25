//! Moves one file into its volume's Recycle Bin by renaming it there, so that nothing can erase it instead.
//!
//! The Shell erases a file it decides it cannot recycle. Measured 2026-12-25 on Windows 11 build 26300 (this
//! project's Windows PC), with a sparse temporary file larger than C:'s 97378 MiB bin:
//! - `SHFileOperationW` with `FOF_ALLOWUNDO | FOF_NOCONFIRMATION | FOF_NOERRORUI | FOF_SILENT` returned 0, reported
//!   no abort and erased it;
//! - `IFileOperation` with `FOFX_RECYCLEONDELETE` and `FOF_NO_UI` still passed `TSF_DELETE_RECYCLE_IF_POSSIBLE` to
//!   `PreDeleteItem`, then erased it, with `PostDeleteItem` reporting success and no Recycle Bin item.
//!
//! So no Shell call is used. The file is renamed, on its own volume and without copying, into
//! `<volume>\$Recycle.Bin\<user SID>\$R<id><ext>`, and the record the Recycle Bin lists and restores from is
//! written beside it as `$I<id><ext>`. A rename either moves the file or leaves it where it was; when anything
//! fails the record is removed and the file stays. The record's layout, read from records the Shell wrote on the
//! same PC and date: version 2 (8 bytes), the file's size (8), the deletion time as a FILETIME (8), the path's
//! length in UTF-16 units including its NUL (4), and the original path in UTF-16 with its NUL.
//!
//! Any user may create folders in `$Recycle.Bin` (on that PC `BUILTIN\Users` has `RX,AD,WA` there), so a folder
//! named after this user's SID could have been made by someone else before the Shell made it. The user's folder
//! is used only when its owner is this user, SYSTEM or Administrators and its DACL allows nobody else anything, as
//! the Shell's own folders on that PC are set (`Administrators`, `SYSTEM` and the user, full control).
//! `$Recycle.Bin` itself must have such an owner and give nobody else a right to delete, delete children or change
//! its owner or DACL. Both folders are opened without following reparse points and without sharing delete, their
//! security is read from those handles, and the handles are held until the rename has finished, so neither folder
//! can be renamed or replaced in between.

use std::fs::{self, File, OpenOptions};
use std::io::{self, Write};
use std::os::windows::ffi::OsStrExt;
use std::os::windows::fs::OpenOptionsExt;
use std::os::windows::io::AsRawHandle;
use std::path::Path;
#[cfg(test)]
use std::path::PathBuf;
use std::time::{SystemTime, UNIX_EPOCH};

use windows_sys::Win32::Foundation::{HANDLE, LocalFree};
use windows_sys::Win32::Security::Authorization::{GetSecurityInfo, SE_FILE_OBJECT};
use windows_sys::Win32::Security::{
    ACCESS_ALLOWED_ACE, ACE_HEADER, ACL, ACL_SIZE_INFORMATION, AclSizeInformation, CreateWellKnownSid,
    DACL_SECURITY_INFORMATION, EqualSid, GetAce, GetAclInformation, OWNER_SECURITY_INFORMATION, PSID,
    SECURITY_MAX_SID_SIZE, WELL_KNOWN_SID_TYPE, WinBuiltinAdministratorsSid, WinLocalSystemSid,
};
use windows_sys::Win32::Storage::FileSystem::{
    BY_HANDLE_FILE_INFORMATION, FILE_ATTRIBUTE_DIRECTORY, FILE_ATTRIBUTE_REPARSE_POINT, FILE_FLAG_BACKUP_SEMANTICS,
    FILE_FLAG_OPEN_REPARSE_POINT, FILE_LIST_DIRECTORY, FILE_READ_ATTRIBUTES, FILE_SHARE_READ, FILE_SHARE_WRITE,
    FILE_TRAVERSE, GetFileInformationByHandle, MOVEFILE_WRITE_THROUGH, MoveFileExW, READ_CONTROL,
};
use windows_sys::Win32::UI::Shell::{SHCNE_DELETE, SHCNF_PATHW, SHChangeNotify};

const ID_LENGTH: usize = 6;
const ID_CHARACTERS: &[u8] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZ0123456789";
/// Seconds from 1601-01-01 to 1970-01-01, in FILETIME's 100-nanosecond units.
const UNIX_EPOCH_AS_FILETIME: u64 = 116_444_736_000_000_000;

/// Moves `path`, of `size` bytes, into the Recycle Bin of the volume whose root is `volume_root` (as
/// `GetVolumePathNameW` gives it, ending in `\`). Any failure leaves the file where it was.
pub(super) fn move_to_recycle_bin(path: &Path, volume_root: &Path, size: u64) -> Result<(), String> {
    let sid = super::confinement::current_user_sid_text().map_err(|error| error.to_string())?;
    let bin = volume_root.join("$Recycle.Bin");
    let folder = bin.join(&sid);
    // Held until the function returns, after the rename.
    let bin_handle = open_folder(&bin)?;
    guarded_parent(&folder_facts(&bin_handle)?).map_err(|reason| format!("{}: {reason}", bin.display()))?;
    let folder_handle = open_folder(&folder)?;
    private_folder(&folder_facts(&folder_handle)?).map_err(|reason| format!("{}: {reason}", folder.display()))?;
    let extension = path
        .extension()
        .map(|extension| format!(".{}", extension.to_string_lossy()))
        .unwrap_or_default();
    let original = wide(path);
    let record = record_bytes(&original, size, filetime_now());
    for attempt in 0..16u64 {
        let id = random_id(attempt);
        let stored = folder.join(format!("$R{id}{extension}"));
        let listed = folder.join(format!("$I{id}{extension}"));
        if fs::symlink_metadata(&stored).is_ok() {
            continue;
        }
        match OpenOptions::new().write(true).create_new(true).open(&listed) {
            Ok(mut file) => {
                if let Err(error) = file.write_all(&record).and_then(|()| file.sync_all()) {
                    drop(file);
                    let _ = fs::remove_file(&listed);
                    return Err(format!("writing the Recycle Bin record failed: {error}"));
                }
            }
            Err(error) if error.kind() == io::ErrorKind::AlreadyExists => continue,
            Err(error) => return Err(format!("creating the Recycle Bin record failed: {error}")),
        }
        if let Err(error) = rename_without_copy(path, &stored) {
            let _ = fs::remove_file(&listed);
            return Err(format!("renaming it into the Recycle Bin failed: {error}"));
        }
        notify_shell(&original);
        return Ok(());
    }
    Err("no free name was found in the Recycle Bin folder".into())
}

/// Who a SID in the folder's owner or DACL is, as far as the check cares.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Principal {
    CurrentUser,
    System,
    Administrators,
    Other,
}

/// One DACL entry: its ACE type, its ACE flags, whom it names and its access mask.
type Entry = (u8, u8, Principal, u32);

/// The owner and DACL entries of a folder; `None` entries means a NULL DACL, which allows everyone everything.
struct FolderFacts {
    owner: Principal,
    entries: Option<Vec<Entry>>,
}

const ACCESS_ALLOWED_ACE_TYPE: u8 = 0;
const ACCESS_DENIED_ACE_TYPE: u8 = 1;
const INHERIT_ONLY_ACE: u8 = 0x08;
/// Rights on `$Recycle.Bin` that would let another user rename, replace or reopen the user's folder:
/// `DELETE`, `FILE_DELETE_CHILD`, `WRITE_DAC`, `WRITE_OWNER` and `GENERIC_ALL`.
const PARENT_GUARDED_RIGHTS: u32 = 0x0001_0000 | 0x0000_0040 | 0x0004_0000 | 0x0008_0000 | 0x1000_0000;

/// Opens a folder without following a reparse point and without sharing delete, so it cannot be renamed, moved
/// or removed while the handle is open, with the right to read its security.
fn open_folder(path: &Path) -> Result<File, String> {
    let file = OpenOptions::new()
        .access_mode(FILE_LIST_DIRECTORY | FILE_TRAVERSE | FILE_READ_ATTRIBUTES | READ_CONTROL)
        .share_mode(FILE_SHARE_READ | FILE_SHARE_WRITE)
        .custom_flags(FILE_FLAG_BACKUP_SEMANTICS | FILE_FLAG_OPEN_REPARSE_POINT)
        .open(path)
        .map_err(|error| {
            format!(
                "this volume's Recycle Bin folder {} cannot be used ({error}); delete any file on the volume once in \
                 File Explorer so that Windows creates it",
                path.display()
            )
        })?;
    // SAFETY: zeroed is a valid BY_HANDLE_FILE_INFORMATION.
    let mut info: BY_HANDLE_FILE_INFORMATION = unsafe { std::mem::zeroed() };
    // SAFETY: the handle is live and `info` is a valid destination.
    if unsafe { GetFileInformationByHandle(file.as_raw_handle() as HANDLE, &mut info) } == 0 {
        return Err(format!(
            "reading {} failed: {}",
            path.display(),
            io::Error::last_os_error()
        ));
    }
    if info.dwFileAttributes & FILE_ATTRIBUTE_REPARSE_POINT != 0
        || info.dwFileAttributes & FILE_ATTRIBUTE_DIRECTORY == 0
    {
        return Err(format!(
            "this volume's Recycle Bin folder {} is not a plain folder",
            path.display()
        ));
    }
    Ok(file)
}

/// Decides whether `$Recycle.Bin` keeps the user's folder safe: owned by the user, SYSTEM or Administrators, and
/// giving nobody else a right to delete, delete children or change owner or DACL. Inherit-only entries do not
/// apply to the folder itself; the user's folder is checked on its own.
fn guarded_parent(facts: &FolderFacts) -> Result<(), String> {
    if facts.owner == Principal::Other {
        return Err("the Recycle Bin belongs to another user".into());
    }
    let Some(entries) = &facts.entries else {
        return Err("the Recycle Bin has no access list, so everyone may change it".into());
    };
    for (kind, flags, principal, mask) in entries {
        match *kind {
            _ if flags & INHERIT_ONLY_ACE != 0 => {}
            ACCESS_ALLOWED_ACE_TYPE if *principal != Principal::Other || mask & PARENT_GUARDED_RIGHTS == 0 => {}
            ACCESS_ALLOWED_ACE_TYPE => {
                return Err("the Recycle Bin lets another user delete or replace its folders".into());
            }
            ACCESS_DENIED_ACE_TYPE => {}
            other => return Err(format!("the Recycle Bin has an access entry of type {other}")),
        }
    }
    Ok(())
}
/// Decides whether the folder is private to this user: owned by the user, SYSTEM or Administrators, and allowing
/// nobody else any access. A deny entry is fine; any other entry type is refused because it is not checked here.
fn private_folder(facts: &FolderFacts) -> Result<(), String> {
    if facts.owner == Principal::Other {
        return Err("the Recycle Bin folder belongs to another user".into());
    }
    let Some(entries) = &facts.entries else {
        return Err("the Recycle Bin folder has no access list, so everyone may use it".into());
    };
    for (kind, _, principal, mask) in entries {
        match *kind {
            ACCESS_ALLOWED_ACE_TYPE if *mask == 0 || *principal != Principal::Other => {}
            ACCESS_ALLOWED_ACE_TYPE => {
                return Err("the Recycle Bin folder gives another user access".into());
            }
            ACCESS_DENIED_ACE_TYPE => {}
            other => return Err(format!("the Recycle Bin folder has an access entry of type {other}")),
        }
    }
    Ok(())
}

/// Reads the open folder's owner and DACL and names each SID in them.
fn folder_facts(folder: &File) -> Result<FolderFacts, String> {
    let user = super::confinement::current_user_sid_bytes().map_err(|error| error.to_string())?;
    let system = well_known_sid(WinLocalSystemSid)?;
    let administrators = well_known_sid(WinBuiltinAdministratorsSid)?;
    let name = |sid: PSID| -> Principal {
        // SAFETY: every SID compared is valid for the duration of the call.
        let same = |known: &[u8]| unsafe { EqualSid(sid, known.as_ptr() as PSID) } != 0;
        if same(&user) {
            Principal::CurrentUser
        } else if same(&system) {
            Principal::System
        } else if same(&administrators) {
            Principal::Administrators
        } else {
            Principal::Other
        }
    };
    let mut owner: PSID = std::ptr::null_mut();
    let mut dacl: *mut ACL = std::ptr::null_mut();
    let mut descriptor: PSID = std::ptr::null_mut();
    // SAFETY: the handle is live with READ_CONTROL and every out pointer is valid for the call.
    let status = unsafe {
        GetSecurityInfo(
            folder.as_raw_handle() as HANDLE,
            SE_FILE_OBJECT,
            OWNER_SECURITY_INFORMATION | DACL_SECURITY_INFORMATION,
            &mut owner,
            std::ptr::null_mut(),
            &mut dacl,
            std::ptr::null_mut(),
            &mut descriptor,
        )
    };
    if status != 0 {
        return Err(format!(
            "reading the Recycle Bin folder's permissions failed: {}",
            io::Error::from_raw_os_error(status as i32)
        ));
    }
    let facts = (|| {
        if owner.is_null() {
            return Err("the Recycle Bin folder has no owner".to_string());
        }
        let owner = name(owner);
        if dacl.is_null() {
            return Ok(FolderFacts { owner, entries: None });
        }
        // SAFETY: zeroed is a valid ACL_SIZE_INFORMATION.
        let mut info: ACL_SIZE_INFORMATION = unsafe { std::mem::zeroed() };
        // SAFETY: the DACL is valid and `info` has the size passed.
        if unsafe {
            GetAclInformation(
                dacl,
                (&mut info as *mut ACL_SIZE_INFORMATION).cast(),
                size_of::<ACL_SIZE_INFORMATION>() as u32,
                AclSizeInformation,
            )
        } == 0
        {
            return Err(format!(
                "reading the Recycle Bin folder's access list failed: {}",
                io::Error::last_os_error()
            ));
        }
        let mut entries = Vec::new();
        for index in 0..info.AceCount {
            let mut ace: *mut std::ffi::c_void = std::ptr::null_mut();
            // SAFETY: the index is below AceCount and `ace` receives a pointer into the DACL.
            if unsafe { GetAce(dacl, index, &mut ace) } == 0 {
                return Err(format!(
                    "reading the Recycle Bin folder's access entry {index} failed: {}",
                    io::Error::last_os_error()
                ));
            }
            // SAFETY: `ace` points at an ACE header inside the DACL.
            let header = unsafe { &*(ace as *const ACE_HEADER) };
            let fits = usize::from(header.AceSize) >= size_of::<ACCESS_ALLOWED_ACE>();
            if matches!(header.AceType, ACCESS_ALLOWED_ACE_TYPE | ACCESS_DENIED_ACE_TYPE) && fits {
                // SAFETY: allowed and denied ACEs share this layout, and the SID starts at SidStart.
                let entry = unsafe { &*(ace as *const ACCESS_ALLOWED_ACE) };
                let sid = (&entry.SidStart as *const u32).cast_mut() as PSID;
                entries.push((header.AceType, header.AceFlags, name(sid), entry.Mask));
            } else {
                entries.push((header.AceType, header.AceFlags, Principal::Other, u32::MAX));
            }
        }
        Ok(FolderFacts {
            owner,
            entries: Some(entries),
        })
    })();
    // SAFETY: GetNamedSecurityInfoW allocated the descriptor with LocalAlloc; owner and DACL point into it.
    unsafe { LocalFree(descriptor as _) };
    facts
}

fn well_known_sid(kind: WELL_KNOWN_SID_TYPE) -> Result<Vec<u8>, String> {
    let mut sid = vec![0u8; SECURITY_MAX_SID_SIZE as usize];
    let mut size = SECURITY_MAX_SID_SIZE;
    // SAFETY: the buffer holds `size` bytes and no domain SID is needed for these types.
    if unsafe { CreateWellKnownSid(kind, std::ptr::null_mut(), sid.as_mut_ptr() as PSID, &mut size) } == 0 {
        return Err(format!(
            "building a well-known SID failed: {}",
            io::Error::last_os_error()
        ));
    }
    sid.truncate(size as usize);
    Ok(sid)
}

/// A rename on one volume. Without `MOVEFILE_COPY_ALLOWED` it never copies and deletes, and without
/// `MOVEFILE_REPLACE_EXISTING` it never replaces a file.
fn rename_without_copy(from: &Path, to: &Path) -> io::Result<()> {
    let (from, to) = (wide(from), wide(to));
    // SAFETY: both names are NUL-terminated and live for the call.
    if unsafe { MoveFileExW(from.as_ptr(), to.as_ptr(), MOVEFILE_WRITE_THROUGH) } == 0 {
        Err(io::Error::last_os_error())
    } else {
        Ok(())
    }
}

/// Tells File Explorer that the file left its folder, so open windows and the Recycle Bin refresh.
fn notify_shell(original: &[u16]) {
    // SAFETY: the path is NUL-terminated and live for the call; the second item is unused for this event.
    unsafe {
        SHChangeNotify(
            SHCNE_DELETE as i32,
            SHCNF_PATHW,
            original.as_ptr().cast(),
            std::ptr::null(),
        )
    };
}

fn wide(path: &Path) -> Vec<u16> {
    path.as_os_str().encode_wide().chain(Some(0)).collect()
}

/// The `$I` record for a file of `size` bytes deleted at `deleted` from the NUL-terminated `original` path.
fn record_bytes(original: &[u16], size: u64, deleted: u64) -> Vec<u8> {
    let mut bytes = Vec::with_capacity(28 + original.len() * 2);
    bytes.extend_from_slice(&2u64.to_le_bytes());
    bytes.extend_from_slice(&size.to_le_bytes());
    bytes.extend_from_slice(&deleted.to_le_bytes());
    bytes.extend_from_slice(&(original.len() as u32).to_le_bytes());
    for unit in original {
        bytes.extend_from_slice(&unit.to_le_bytes());
    }
    bytes
}

fn filetime_now() -> u64 {
    let since = SystemTime::now().duration_since(UNIX_EPOCH).unwrap_or_default();
    UNIX_EPOCH_AS_FILETIME + (since.as_nanos() / 100) as u64
}

/// Six characters of `A`–`Z` and `0`–`9`, as the Shell names its items, varied by time, process and attempt.
fn random_id(attempt: u64) -> String {
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_nanos() as u64;
    let mut state = nanos ^ (u64::from(std::process::id()) << 32) ^ attempt.wrapping_mul(0x9e37_79b9_7f4a_7c15);
    let mut id = String::with_capacity(ID_LENGTH);
    for _ in 0..ID_LENGTH {
        state ^= state << 13;
        state ^= state >> 7;
        state ^= state << 17;
        id.push(ID_CHARACTERS[(state % ID_CHARACTERS.len() as u64) as usize] as char);
    }
    id
}

/// Where the Recycle Bin keeps a moved file, for tests that look for it.
#[cfg(test)]
fn stored_files(volume_root: &Path) -> Vec<PathBuf> {
    let sid = super::confinement::current_user_sid_text().unwrap();
    fs::read_dir(volume_root.join("$Recycle.Bin").join(sid))
        .map(|entries| {
            entries
                .filter_map(|entry| entry.ok().map(|entry| entry.path()))
                .collect()
        })
        .unwrap_or_default()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_a_folder_private_to_this_user_is_used() {
        let shell_made = FolderFacts {
            owner: Principal::CurrentUser,
            entries: Some(vec![
                (ACCESS_ALLOWED_ACE_TYPE, 0, Principal::Administrators, 0x1f01ff),
                (ACCESS_ALLOWED_ACE_TYPE, 0, Principal::System, 0x1f01ff),
                (ACCESS_ALLOWED_ACE_TYPE, 0, Principal::CurrentUser, 0x1f01ff),
            ]),
        };
        assert_eq!(private_folder(&shell_made), Ok(()));
        let owned_by_system = FolderFacts {
            owner: Principal::System,
            entries: Some(vec![(ACCESS_ALLOWED_ACE_TYPE, 0, Principal::CurrentUser, 0x1f01ff)]),
        };
        assert_eq!(private_folder(&owned_by_system), Ok(()));
        let with_a_deny = FolderFacts {
            owner: Principal::CurrentUser,
            entries: Some(vec![(ACCESS_DENIED_ACE_TYPE, 0, Principal::Other, 0x1f01ff)]),
        };
        assert_eq!(private_folder(&with_a_deny), Ok(()));

        let made_by_someone_else = FolderFacts {
            owner: Principal::Other,
            entries: Some(vec![(ACCESS_ALLOWED_ACE_TYPE, 0, Principal::CurrentUser, 0x1f01ff)]),
        };
        assert!(
            private_folder(&made_by_someone_else)
                .unwrap_err()
                .contains("another user")
        );
        let shared = FolderFacts {
            owner: Principal::CurrentUser,
            entries: Some(vec![(ACCESS_ALLOWED_ACE_TYPE, 0, Principal::Other, 0x120089)]),
        };
        assert!(private_folder(&shared).unwrap_err().contains("another user access"));
        let open = FolderFacts {
            owner: Principal::CurrentUser,
            entries: None,
        };
        assert!(private_folder(&open).unwrap_err().contains("no access list"));
        let unknown = FolderFacts {
            owner: Principal::CurrentUser,
            entries: Some(vec![(5, 0, Principal::Other, u32::MAX)]),
        };
        assert!(private_folder(&unknown).unwrap_err().contains("type 5"));
    }

    #[test]
    fn the_recycle_bin_must_not_let_others_replace_the_users_folder() {
        // As C:\$Recycle.Bin is set on the project's Windows PC.
        let shell_made = FolderFacts {
            owner: Principal::System,
            entries: Some(vec![
                (ACCESS_ALLOWED_ACE_TYPE, 0, Principal::Administrators, 0x1f01ff),
                (
                    ACCESS_ALLOWED_ACE_TYPE,
                    INHERIT_ONLY_ACE | 0x03,
                    Principal::Administrators,
                    0x1000_0000,
                ),
                (ACCESS_ALLOWED_ACE_TYPE, 0, Principal::System, 0x1f01ff),
                (ACCESS_ALLOWED_ACE_TYPE, 0, Principal::Other, 0x1200a9 | 0x4 | 0x100),
            ]),
        };
        assert_eq!(guarded_parent(&shell_made), Ok(()));
        let inherit_only_for_others = FolderFacts {
            owner: Principal::System,
            entries: Some(vec![(
                ACCESS_ALLOWED_ACE_TYPE,
                INHERIT_ONLY_ACE,
                Principal::Other,
                0x1000_0000,
            )]),
        };
        assert_eq!(guarded_parent(&inherit_only_for_others), Ok(()));
        for right in [0x0001_0000, 0x40, 0x0004_0000, 0x0008_0000, 0x1000_0000] {
            let open = FolderFacts {
                owner: Principal::System,
                entries: Some(vec![(ACCESS_ALLOWED_ACE_TYPE, 0, Principal::Other, 0x1200a9 | right)]),
            };
            assert!(
                guarded_parent(&open).unwrap_err().contains("another user"),
                "{right:#x}"
            );
        }
        let foreign = FolderFacts {
            owner: Principal::Other,
            entries: Some(Vec::new()),
        };
        assert!(guarded_parent(&foreign).is_err());
        let null = FolderFacts {
            owner: Principal::System,
            entries: None,
        };
        assert!(guarded_parent(&null).is_err());
    }

    #[test]
    fn a_folder_this_user_made_is_private() {
        let folder = std::env::temp_dir().join(crate::files::unique_name("mmr-recycle-private-"));
        fs::create_dir_all(&folder).unwrap();
        let facts = open_folder(&folder).and_then(|handle| folder_facts(&handle));
        let _ = fs::remove_dir_all(&folder);
        let facts = facts.unwrap();
        assert_ne!(facts.owner, Principal::Other);
        assert!(facts.entries.is_some());
    }

    #[test]
    fn the_record_has_the_layout_the_recycle_bin_reads() {
        let original: Vec<u16> = "C:\\a.mp4".encode_utf16().chain(Some(0)).collect();
        let bytes = record_bytes(&original, 54, 0x01dc_74d0_0000_0000);
        assert_eq!(bytes.len(), 28 + original.len() * 2);
        assert_eq!(u64::from_le_bytes(bytes[0..8].try_into().unwrap()), 2);
        assert_eq!(u64::from_le_bytes(bytes[8..16].try_into().unwrap()), 54);
        assert_eq!(
            u64::from_le_bytes(bytes[16..24].try_into().unwrap()),
            0x01dc_74d0_0000_0000
        );
        assert_eq!(u32::from_le_bytes(bytes[24..28].try_into().unwrap()), 9);
        assert_eq!(&bytes[28..30], &[b'C', 0]);
        assert_eq!(&bytes[bytes.len() - 2..], &[0, 0]);
    }

    #[test]
    fn item_names_use_the_shells_characters() {
        let id = random_id(3);
        assert_eq!(id.len(), ID_LENGTH);
        assert!(id.bytes().all(|byte| ID_CHARACTERS.contains(&byte)), "{id}");
        assert_ne!(random_id(1), random_id(2));
    }

    #[test]
    fn the_deletion_time_is_a_filetime_after_2026() {
        // 2026-01-01T00:00:00Z as a FILETIME.
        assert!(filetime_now() > 134_115_840_000_000_000);
    }

    #[test]
    fn a_missing_recycle_bin_folder_refuses_and_keeps_the_file() {
        let folder = std::env::temp_dir().join(crate::files::unique_name("mmr-recycle-missing-"));
        fs::create_dir_all(&folder).unwrap();
        let file = folder.join("kept.mp4");
        fs::write(&file, b"kept").unwrap();
        let result = move_to_recycle_bin(&file, &folder, 4);
        let kept = file.exists();
        let _ = fs::remove_dir_all(&folder);
        assert!(result.unwrap_err().contains("Recycle Bin folder"));
        assert!(kept);
    }

    #[test]
    #[ignore = "moves a temporary file to the current user's Recycle Bin on the temporary folder's volume"]
    fn a_temporary_file_goes_to_the_recycle_bin_with_its_record() {
        let folder = std::env::temp_dir().join(crate::files::unique_name("mmr-recycle-"));
        fs::create_dir_all(&folder).unwrap();
        let file = folder.join("moved.mp4");
        fs::write(&file, b"meeting minutes runner recycle test").unwrap();
        let root = PathBuf::from(format!("{}\\", &folder.to_string_lossy()[..2]));
        let before = stored_files(&root);
        let result = move_to_recycle_bin(&file, &root, 35);
        let gone = !file.exists();
        let added: Vec<PathBuf> = stored_files(&root)
            .into_iter()
            .filter(|path| !before.contains(path))
            .collect();
        let _ = fs::remove_dir_all(&folder);
        assert_eq!(result, Ok(()));
        assert!(gone);
        assert_eq!(added.len(), 2, "{added:?}");
        let record = added
            .iter()
            .find(|path| path.file_name().unwrap().to_string_lossy().starts_with("$I"))
            .unwrap();
        let bytes = fs::read(record).unwrap();
        let path: Vec<u16> = bytes[28..]
            .chunks(2)
            .map(|pair| u16::from_le_bytes([pair[0], pair[1]]))
            .collect();
        assert_eq!(
            String::from_utf16_lossy(&path).trim_end_matches('\0'),
            file.to_string_lossy()
        );
    }
}
