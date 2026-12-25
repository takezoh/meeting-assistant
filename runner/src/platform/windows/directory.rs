//! Directory handles for the Windows backend: opens each folder from the root down without following
//! links, keeps the handles while the Directory lives, and reads, publishes and cleans up files relative
//! to it.

use std::fs::{self, File, OpenOptions};
use std::io::{self, Read, Seek, SeekFrom, Write};
use std::os::windows::ffi::OsStrExt;
use std::os::windows::fs::OpenOptionsExt;
use std::os::windows::io::AsRawHandle;
use std::path::{Component, Path, PathBuf};

use windows_sys::Win32::Foundation::{ERROR_ALREADY_EXISTS, ERROR_FILE_EXISTS, HANDLE};
use windows_sys::Win32::Storage::FileSystem::{
    BY_HANDLE_FILE_INFORMATION, FILE_ATTRIBUTE_DIRECTORY, FILE_ATTRIBUTE_REPARSE_POINT, FILE_FLAG_BACKUP_SEMANTICS,
    FILE_FLAG_OPEN_REPARSE_POINT, FILE_READ_ATTRIBUTES, FILE_SHARE_DELETE, FILE_SHARE_READ, FILE_SHARE_WRITE,
    FILE_TRAVERSE, FILE_TYPE_DISK, GetFileInformationByHandle, GetFileType, GetVolumeInformationByHandleW,
    MOVEFILE_WRITE_THROUGH, MoveFileExW,
};

use crate::error::{Context, Error, Result};
use crate::protocol::RelativePath;
use crate::sha256::Sha256;

use super::plain_path;

fn open_directory(path: &Path) -> io::Result<File> {
    OpenOptions::new()
        .access_mode(FILE_TRAVERSE | FILE_READ_ATTRIBUTES)
        .share_mode(FILE_SHARE_READ | FILE_SHARE_WRITE)
        .custom_flags(FILE_FLAG_BACKUP_SEMANTICS | FILE_FLAG_OPEN_REPARSE_POINT)
        .open(path)
}

fn file_info(file: &File) -> io::Result<BY_HANDLE_FILE_INFORMATION> {
    let mut info: BY_HANDLE_FILE_INFORMATION = unsafe { std::mem::zeroed() };
    // SAFETY: the handle is open for the call and `info` is a valid destination.
    let ok = unsafe { GetFileInformationByHandle(file.as_raw_handle() as HANDLE, &mut info) };
    if ok == 0 {
        Err(io::Error::last_os_error())
    } else {
        Ok(info)
    }
}

fn get_file_type(file: &File) -> u32 {
    // SAFETY: `file` is a live open handle for the call.
    unsafe { GetFileType(file.as_raw_handle() as HANDLE) }
}

/// `FILE_SUPPORTS_HARD_LINKS` from the file system flags; windows-sys has it only under another feature.
const FILE_SUPPORTS_HARD_LINKS: u32 = 0x0040_0000;

/// Whether the volume holding `file` can give a file more than one name.
///
/// Google Drive for desktop's drive reports itself as FAT32 without this flag and answers 0 for every file's
/// link count (measured on Windows 11 build 26300 on 2026-12-24); NTFS sets it.
fn volume_has_hard_links(file: &File) -> io::Result<bool> {
    let mut flags = 0u32;
    // SAFETY: the handle is open for the call; only the flags are asked for, every buffer is null with size 0.
    let ok = unsafe {
        GetVolumeInformationByHandleW(
            file.as_raw_handle() as HANDLE,
            std::ptr::null_mut(),
            0,
            std::ptr::null_mut(),
            std::ptr::null_mut(),
            &mut flags,
            std::ptr::null_mut(),
            0,
        )
    };
    if ok == 0 {
        Err(io::Error::last_os_error())
    } else {
        Ok(flags & FILE_SUPPORTS_HARD_LINKS != 0)
    }
}

/// Renames `from` to `to` on the same volume, failing rather than replacing an existing `to`.
fn move_without_replacing(from: &Path, to: &Path) -> io::Result<()> {
    let wide = |path: &Path| -> Vec<u16> { path.as_os_str().encode_wide().chain(Some(0)).collect() };
    let (from, to) = (wide(from), wide(to));
    // SAFETY: both names are NUL-terminated and live for the call. Without MOVEFILE_REPLACE_EXISTING the
    // call fails when `to` exists.
    let ok = unsafe { MoveFileExW(from.as_ptr(), to.as_ptr(), MOVEFILE_WRITE_THROUGH) };
    if ok == 0 {
        Err(io::Error::last_os_error())
    } else {
        Ok(())
    }
}

fn check_directory(file: &File, path: &Path) -> io::Result<()> {
    let info = file_info(file)?;
    if info.dwFileAttributes & FILE_ATTRIBUTE_REPARSE_POINT != 0 {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            format!("{} is a link", path.display()),
        ));
    }
    if get_file_type(file) != FILE_TYPE_DISK || info.dwFileAttributes & FILE_ATTRIBUTE_DIRECTORY == 0 {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            format!("{} is not a directory", path.display()),
        ));
    }
    Ok(())
}

#[derive(Clone, Copy, PartialEq, Eq)]
struct FileIdentity {
    volume: u32,
    index_high: u32,
    index_low: u32,
}

struct EntryInfo {
    info: BY_HANDLE_FILE_INFORMATION,
    disk: bool,
    /// Whether the volume can hold hard links. It is asked only when the link count is 0, the one case where
    /// the answer matters, and is true otherwise.
    volume_has_hard_links: bool,
}

impl EntryInfo {
    fn read(file: &File) -> io::Result<Self> {
        let info = file_info(file)?;
        let volume_has_hard_links = info.nNumberOfLinks != 0 || volume_has_hard_links(file)?;
        Ok(Self {
            info,
            disk: get_file_type(file) == FILE_TYPE_DISK,
            volume_has_hard_links,
        })
    }

    fn identity(&self) -> FileIdentity {
        FileIdentity {
            volume: self.info.dwVolumeSerialNumber,
            index_high: self.info.nFileIndexHigh,
            index_low: self.info.nFileIndexLow,
        }
    }

    fn is_regular(&self) -> bool {
        self.disk
            && self.info.dwFileAttributes & FILE_ATTRIBUTE_REPARSE_POINT == 0
            && self.info.dwFileAttributes & FILE_ATTRIBUTE_DIRECTORY == 0
    }

    fn links(&self) -> u32 {
        self.info.nNumberOfLinks
    }

    /// Whether this file has no other name. A link count of 1 says so. A volume that cannot hold hard links
    /// gives every file a single name, and some such volumes report the count as 0; on a volume that can hold
    /// them, 0 is not trusted.
    fn single_name(&self) -> bool {
        match self.links() {
            1 => true,
            0 => !self.volume_has_hard_links,
            _ => false,
        }
    }

    fn size(&self) -> u64 {
        ((self.info.nFileSizeHigh as u64) << 32) | self.info.nFileSizeLow as u64
    }
}

/// Reads one entry below a held parent without following a reparse point or waiting on a pipe.
fn entry_info(parent: &Path, name: &str) -> io::Result<Option<EntryInfo>> {
    let file = match OpenOptions::new()
        .access_mode(FILE_READ_ATTRIBUTES)
        .share_mode(FILE_SHARE_READ | FILE_SHARE_WRITE | FILE_SHARE_DELETE)
        .custom_flags(FILE_FLAG_BACKUP_SEMANTICS | FILE_FLAG_OPEN_REPARSE_POINT)
        .open(parent.join(name))
    {
        Ok(file) => file,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(None),
        Err(error) => return Err(error),
    };
    Ok(Some(EntryInfo::read(&file)?))
}

/// Opens a placement receipt without sharing deletion, holding its name in place while it is linked.
fn open_receipt(path: &Path) -> io::Result<File> {
    OpenOptions::new()
        .access_mode(FILE_READ_ATTRIBUTES)
        .share_mode(FILE_SHARE_READ | FILE_SHARE_WRITE)
        .custom_flags(FILE_FLAG_BACKUP_SEMANTICS | FILE_FLAG_OPEN_REPARSE_POINT)
        .open(path)
}

fn placement_names(id: &str, target: &str) -> Result<(String, String)> {
    if id.contains('\0') {
        return Err(Error::new("invalid placement receipt"));
    }
    let receipt = format!(".mmr-{id}");
    let temporary = format!(".mmr-copy-{id}");
    if target.eq_ignore_ascii_case(&receipt) || target.eq_ignore_ascii_case(&temporary) {
        return Err(Error::new("report path matches a temporary placement name"));
    }
    Ok((receipt, temporary))
}

fn already_exists(error: &io::Error) -> bool {
    error.kind() == io::ErrorKind::AlreadyExists
        || matches!(
            error.raw_os_error(),
            Some(code) if code == ERROR_ALREADY_EXISTS as i32 || code == ERROR_FILE_EXISTS as i32
        )
}

fn remove_placement_file(parent: &Path, name: &str, known_link: &str) -> Result<()> {
    let Some(info) = entry_info(parent, name).context(|| format!("reading {name}"))? else {
        return Ok(());
    };
    let linked = info.links() == 2
        && entry_info(parent, known_link)
            .context(|| format!("reading {known_link}"))?
            .is_some_and(|link| link.identity() == info.identity());
    if !info.is_regular() || !(info.single_name() || linked) {
        return Err(Error::new(format!("unexpected placement file {name}")));
    }
    match fs::remove_file(parent.join(name)) {
        Ok(()) => Ok(()),
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(()),
        Err(error) => Err(error).context(|| format!("removing {name}")),
    }
}

fn component_paths(path: &Path) -> io::Result<Vec<PathBuf>> {
    let mut current = PathBuf::new();
    let mut steps = Vec::new();
    let mut rooted = false;
    for component in path.components() {
        match component {
            Component::Prefix(_) => current.push(component.as_os_str()),
            Component::RootDir => {
                current.push(component.as_os_str());
                steps.push(current.clone());
                rooted = true;
            }
            Component::Normal(name) => {
                if !rooted {
                    return Err(io::Error::new(
                        io::ErrorKind::InvalidInput,
                        "invalid directory component",
                    ));
                }
                current.push(name);
                steps.push(current.clone());
            }
            _ => {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidInput,
                    "invalid directory component",
                ));
            }
        }
    }
    if !rooted {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "expected an absolute directory",
        ));
    }
    Ok(steps)
}

/// Nothing untrusted writes in a job folder on Windows today: neither Claude nor a custom script runs there.
/// Revisit this handle walk before stage 2 is allowed to write in a job folder there.
pub struct Directory {
    path: PathBuf,
    /// Ancestor handles from the root down, including this folder, deny deletion while held.
    _guards: Vec<File>,
}

impl Directory {
    pub fn open(path: &Path) -> Result<Self> {
        let path = plain_path(path.to_path_buf())?;
        Self::walk(&path, false).context(|| format!("opening a directory in {}", path.display()))
    }

    pub fn open_if_exists(path: &Path) -> Result<Option<Self>> {
        let path = plain_path(path.to_path_buf())?;
        match Self::walk(&path, false) {
            Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(None),
            result => result
                .map(Some)
                .context(|| format!("opening a directory in {}", path.display())),
        }
    }

    pub fn ensure(path: &Path) -> Result<Self> {
        let path = plain_path(path.to_path_buf())?;
        Self::walk(&path, true).context(|| format!("making a directory in {}", path.display()))
    }

    fn walk(path: &Path, create: bool) -> io::Result<Self> {
        if !path.is_absolute() {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "expected an absolute directory",
            ));
        }
        let mut guards = Vec::new();
        for step in component_paths(path)? {
            let file = match open_directory(&step) {
                Err(error) if create && error.kind() == io::ErrorKind::NotFound => {
                    match fs::create_dir(&step) {
                        Ok(()) => {}
                        Err(error) if error.kind() == io::ErrorKind::AlreadyExists => {}
                        Err(error) => return Err(error),
                    }
                    open_directory(&step)?
                }
                result => result?,
            };
            check_directory(&file, &step)?;
            guards.push(file);
        }
        Ok(Self {
            path: path.to_path_buf(),
            _guards: guards,
        })
    }

    fn open_parent_path(&self, path: &RelativePath) -> io::Result<(PathBuf, Vec<File>)> {
        let parts: Vec<&str> = path.as_str().split('/').collect();
        let mut current = self.path.clone();
        let mut guards = Vec::new();
        for name in &parts[..parts.len() - 1] {
            current.push(name);
            let file = open_directory(&current)?;
            check_directory(&file, &current)?;
            guards.push(file);
        }
        Ok((current, guards))
    }

    fn open_parent(&self, path: &RelativePath) -> Result<(PathBuf, Vec<File>)> {
        self.open_parent_path(path)
            .context(|| format!("opening the parent of {path}"))
    }

    pub fn trusted_input(&self, path: &RelativePath, max_size: u64) -> Result<File> {
        let (parent, _guards) = self.open_parent(path)?;
        let leaf = parent.join(path.filename());
        let file = OpenOptions::new()
            .read(true)
            .share_mode(FILE_SHARE_READ | FILE_SHARE_WRITE | FILE_SHARE_DELETE)
            .custom_flags(FILE_FLAG_BACKUP_SEMANTICS | FILE_FLAG_OPEN_REPARSE_POINT)
            .open(&leaf)
            .context(|| format!("opening {path}"))?;
        let entry = EntryInfo::read(&file).context(|| format!("reading {path}"))?;
        let size = entry.size();
        let regular = entry.is_regular() && entry.single_name() && (1..=max_size).contains(&size);
        if !regular {
            return Err(Error::new(format!(
                "{path} is not a regular file of its own within the size limit"
            )));
        }
        Ok(file)
    }

    pub fn has_regular_file(&self, path: &RelativePath) -> Result<bool> {
        let parts: Vec<&str> = path.as_str().split('/').collect();
        let mut parent = self.path.clone();
        let mut _guards = Vec::new();
        for name in &parts[..parts.len() - 1] {
            parent.push(name);
            let file = match open_directory(&parent) {
                Ok(file) => file,
                Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(false),
                Err(error) => {
                    return Err(error).context(|| format!("opening the parent of {path}: {}", parent.display()));
                }
            };
            check_directory(&file, &parent).context(|| format!("opening the parent of {path}"))?;
            _guards.push(file);
        }
        let leaf = parent.join(path.filename());
        let file = match OpenOptions::new()
            .access_mode(FILE_READ_ATTRIBUTES)
            .share_mode(FILE_SHARE_READ | FILE_SHARE_WRITE | FILE_SHARE_DELETE)
            .custom_flags(FILE_FLAG_BACKUP_SEMANTICS | FILE_FLAG_OPEN_REPARSE_POINT)
            .open(&leaf)
        {
            Ok(file) => file,
            Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(false),
            Err(error) => return Err(error).context(|| format!("reading {path}")),
        };
        let entry = EntryInfo::read(&file).context(|| format!("reading {path}"))?;
        if entry.is_regular() {
            Ok(true)
        } else {
            Err(Error::new(format!("{path} is not a regular file")))
        }
    }

    pub fn ensure_relative_parents(&self, path: &RelativePath) -> Result<()> {
        let parts: Vec<&str> = path.as_str().split('/').collect();
        let mut current = self.path.clone();
        let mut _guards = Vec::new();
        for name in &parts[..parts.len() - 1] {
            current.push(name);
            let file = match open_directory(&current) {
                Ok(file) => file,
                Err(error) if error.kind() == io::ErrorKind::NotFound => {
                    match fs::create_dir(&current) {
                        Ok(()) => {}
                        Err(error) if error.kind() == io::ErrorKind::AlreadyExists => {}
                        Err(error) => return Err(error).context(|| format!("making a folder for {path}")),
                    }
                    open_directory(&current)
                        .context(|| format!("opening the parent of {path}: {}", current.display()))?
                }
                Err(error) => {
                    return Err(error).context(|| format!("opening the parent of {path}: {}", current.display()));
                }
            };
            check_directory(&file, &current).context(|| format!("opening the parent of {path}"))?;
            _guards.push(file);
        }
        Ok(())
    }

    pub fn publish(&self, path: &RelativePath, id: &str, artifact: File, size: u64) -> Result<()> {
        let mut artifact = artifact;
        self.publish_with(path, id, &mut artifact, size, |_| Ok(()), None)
    }

    pub fn publish_recording(&self, path: &RelativePath, id: &str, source: File, size: u64, mtime: f64) -> Result<()> {
        let mut source = source;
        self.publish_with(
            path,
            id,
            &mut source,
            size,
            |file| check_recording(file, size, mtime),
            None,
        )
    }

    /// Publishes a recording copy and checks the SHA-256 of the bytes copied before sealing.
    pub fn publish_recording_with_sha256(
        &self,
        path: &RelativePath,
        id: &str,
        source: File,
        size: u64,
        mtime: f64,
        sha256: &str,
    ) -> Result<()> {
        let mut source = source;
        self.publish_with(
            path,
            id,
            &mut source,
            size,
            |file| check_recording(file, size, mtime),
            Some(sha256),
        )
    }

    fn publish_with(
        &self,
        path: &RelativePath,
        id: &str,
        source: &mut File,
        size: u64,
        verify: impl Fn(&File) -> Result<()>,
        expected_sha256: Option<&str>,
    ) -> Result<()> {
        let target = path.filename();
        let (receipt, temporary) = placement_names(id, target)?;
        verify(source)?;
        let (parent, guards) = self
            .open_parent_path(path)
            .context(|| format!("opening the parent of {path}"))?;
        let parent_handle = guards
            .last()
            .or(self._guards.last())
            .expect("a directory holds its own handle");
        let hard_links = volume_has_hard_links(parent_handle).context(|| format!("reading the volume of {path}"))?;
        if hard_links {
            Self::link_into_place(
                path,
                &parent,
                &receipt,
                &temporary,
                source,
                size,
                verify,
                expected_sha256,
            )
        } else {
            Self::rename_into_place(path, &parent, &temporary, source, size, verify, expected_sha256)
        }
    }

    /// Places a file on a volume that can hold hard links: the copy is sealed as a receipt, a second name of the
    /// same file, and the target becomes a third name. A retry recognises its own target by file identity.
    #[allow(clippy::too_many_arguments)]
    fn link_into_place(
        path: &RelativePath,
        parent: &Path,
        receipt: &str,
        temporary: &str,
        source: &mut File,
        size: u64,
        verify: impl Fn(&File) -> Result<()>,
        expected_sha256: Option<&str>,
    ) -> Result<()> {
        let target = path.filename();
        let receipt_path = parent.join(receipt);
        let temporary_path = parent.join(temporary);
        let target_path = parent.join(target);
        let prepared = match open_receipt(&receipt_path) {
            Ok(file) => file,
            Err(error) if error.kind() == io::ErrorKind::NotFound => {
                if entry_info(parent, target)
                    .context(|| format!("reading {path}"))?
                    .is_some()
                {
                    return Err(Error::new(format!("{path} already exists or cannot be opened safely")));
                }
                let mut out = OpenOptions::new()
                    .write(true)
                    .create_new(true)
                    .share_mode(FILE_SHARE_READ | FILE_SHARE_WRITE)
                    .custom_flags(FILE_FLAG_OPEN_REPARSE_POINT)
                    .open(&temporary_path)
                    .context(|| format!("creating the temporary placement copy for {path}"))?;
                let copied: Result<()> = copy_limited(source, &mut out, size, expected_sha256)
                    .and_then(|()| out.sync_all().map_err(Error::from));
                drop(out);
                let sealed = copied.and_then(|()| verify(source)).and_then(|()| {
                    fs::hard_link(&temporary_path, &receipt_path).context(|| "sealing the placement receipt".into())
                });
                let removed = fs::remove_file(&temporary_path);
                sealed?;
                removed.context(|| "removing the temporary placement copy".into())?;
                open_receipt(&receipt_path).context(|| "opening the placement receipt".into())?
            }
            Err(error) => return Err(error).context(|| "opening the placement receipt".into()),
        };
        let expected = EntryInfo::read(&prepared).context(|| "reading the placement receipt".into())?;
        if !expected.is_regular() || expected.links() == 0 || expected.links() > 2 || expected.size() != size {
            return Err(Error::new("invalid placement receipt"));
        }
        match fs::hard_link(&receipt_path, &target_path) {
            Ok(()) => Ok(()),
            Err(error) if already_exists(&error) => {
                let existing = entry_info(parent, target).context(|| format!("reading {path}"))?;
                if existing.is_some_and(|actual| actual.is_regular() && actual.identity() == expected.identity()) {
                    Ok(())
                } else {
                    Err(Error::new(format!("{path} already exists")))
                }
            }
            Err(error) => Err(error).context(|| format!("placing {path}")),
        }
    }

    /// Places a file on a volume that cannot hold hard links, where every file has a single name: the copy is
    /// renamed to the target without replacing an existing file. No receipt is left. A retry, after an
    /// interruption between the rename and the state being saved, recognises its own target by its bytes,
    /// because such a volume may give no usable file identity.
    fn rename_into_place(
        path: &RelativePath,
        parent: &Path,
        temporary: &str,
        source: &mut File,
        size: u64,
        verify: impl Fn(&File) -> Result<()>,
        expected_sha256: Option<&str>,
    ) -> Result<()> {
        let target = path.filename();
        let temporary_path = parent.join(temporary);
        let target_path = parent.join(target);
        if entry_info(parent, target)
            .context(|| format!("reading {path}"))?
            .is_some()
        {
            return Self::same_bytes_in_place(path, &target_path, source, size, expected_sha256);
        }
        let mut out = OpenOptions::new()
            .write(true)
            .create_new(true)
            .share_mode(FILE_SHARE_READ | FILE_SHARE_WRITE)
            .custom_flags(FILE_FLAG_OPEN_REPARSE_POINT)
            .open(&temporary_path)
            .context(|| format!("creating the temporary placement copy for {path}"))?;
        let copied: Result<()> =
            copy_limited(source, &mut out, size, expected_sha256).and_then(|()| out.sync_all().map_err(Error::from));
        drop(out);
        if let Err(error) = copied.and_then(|()| verify(source)) {
            fs::remove_file(&temporary_path).context(|| "removing the temporary placement copy".into())?;
            return Err(error);
        }
        match move_without_replacing(&temporary_path, &target_path) {
            Ok(()) => Ok(()),
            Err(error) => {
                fs::remove_file(&temporary_path).context(|| "removing the temporary placement copy".into())?;
                if already_exists(&error) {
                    Self::same_bytes_in_place(path, &target_path, source, size, expected_sha256)
                } else {
                    Err(error).context(|| format!("placing {path}"))
                }
            }
        }
    }

    /// Accepts an existing target only when it is a regular file of its own holding exactly the source's bytes.
    fn same_bytes_in_place(
        path: &RelativePath,
        target_path: &Path,
        source: &mut File,
        size: u64,
        expected_sha256: Option<&str>,
    ) -> Result<()> {
        let already = || Error::new(format!("{path} already exists"));
        let mut existing = OpenOptions::new()
            .read(true)
            .share_mode(FILE_SHARE_READ)
            .custom_flags(FILE_FLAG_BACKUP_SEMANTICS | FILE_FLAG_OPEN_REPARSE_POINT)
            .open(target_path)
            .context(|| format!("opening {path}"))?;
        let entry = EntryInfo::read(&existing).context(|| format!("reading {path}"))?;
        if !entry.is_regular() || !entry.single_name() || entry.size() != size {
            return Err(already());
        }
        source
            .seek(SeekFrom::Start(0))
            .context(|| "rereading the verified artifact".into())?;
        let mut ours = vec![0u8; 64 * 1024];
        let mut theirs = vec![0u8; 64 * 1024];
        let mut hasher = expected_sha256.map(|_| Sha256::new());
        let mut left = size;
        while left > 0 {
            let chunk = left.min(ours.len() as u64) as usize;
            source
                .read_exact(&mut ours[..chunk])
                .context(|| "rereading the verified artifact".into())?;
            existing
                .read_exact(&mut theirs[..chunk])
                .context(|| format!("reading {path}"))?;
            if ours[..chunk] != theirs[..chunk] {
                return Err(already());
            }
            if let Some(hasher) = &mut hasher {
                hasher.update(&ours[..chunk]);
            }
            left -= chunk as u64;
        }
        if let (Some(hasher), Some(expected)) = (hasher, expected_sha256)
            && !hasher.hex().eq_ignore_ascii_case(expected)
        {
            return Err(Error::new("recording changed while copying it"));
        }
        Ok(())
    }

    pub fn clean_publication(&self, path: &RelativePath, id: &str, remove_receipt: bool) -> Result<()> {
        let (parent, _guards) = match self.open_parent_path(path) {
            Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(()),
            result => result.context(|| format!("opening the parent of {path}"))?,
        };
        let (receipt, temporary) = placement_names(id, path.filename())?;
        remove_placement_file(&parent, &temporary, &receipt)?;
        if remove_receipt {
            remove_placement_file(&parent, &receipt, path.filename())?;
        }
        Ok(())
    }
}

fn copy_limited(source: &mut File, out: &mut File, size: u64, expected_sha256: Option<&str>) -> Result<()> {
    let mut limited = (&mut *source).take(size.saturating_add(1));
    match expected_sha256 {
        None => match io::copy(&mut limited, out) {
            Ok(written) if written == size => Ok(()),
            Ok(_) => Err(Error::new("verified artifact changed size while placing it")),
            Err(error) => Err(Error::from(error)),
        },
        Some(expected) => {
            let mut hasher = Sha256::new();
            let mut buffer = [0u8; 64 * 1024];
            let mut written = 0u64;
            loop {
                let read = limited.read(&mut buffer)?;
                if read == 0 {
                    break;
                }
                out.write_all(&buffer[..read])?;
                hasher.update(&buffer[..read]);
                written += read as u64;
            }
            if written != size {
                return Err(Error::new("verified artifact changed size while placing it"));
            }
            if !hasher.hex().eq_ignore_ascii_case(expected) {
                return Err(Error::new("recording changed while copying it"));
            }
            Ok(())
        }
    }
}

fn check_recording(file: &File, size: u64, mtime: f64) -> Result<()> {
    let metadata = file.metadata()?;
    if metadata.len() != size || super::mtime(&metadata) != mtime {
        return Err(Error::new("recording changed while copying it"));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::files::unique_name;
    use crate::platform::mtime;
    use crate::setup::sha256_hex;

    struct TestDir(PathBuf);

    impl TestDir {
        fn new(prefix: &str) -> Self {
            let root = std::env::temp_dir().join(unique_name(prefix));
            fs::create_dir_all(&root).unwrap();
            TestDir(crate::platform::plain_path(fs::canonicalize(&root).unwrap()).unwrap())
        }

        fn path(&self, name: &str) -> PathBuf {
            self.0.join(name)
        }
    }

    impl Drop for TestDir {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    #[test]
    fn a_report_is_placed_and_an_existing_target_is_never_overwritten() {
        let tmp = TestDir::new("mmr-report-");
        let artifact = tmp.path("artifact.html");
        fs::write(&artifact, b"report").unwrap();
        let directory = Directory::open(&tmp.0).unwrap();
        let target = RelativePath::new("minutes.html").unwrap();
        let id = "artifact-1-2-3";
        directory
            .publish(&target, id, fs::File::open(&artifact).unwrap(), 6)
            .unwrap();
        assert_eq!(fs::read(tmp.path("minutes.html")).unwrap(), b"report");
        assert!(tmp.path(".mmr-artifact-1-2-3").is_file());
        assert!(!tmp.path(".mmr-copy-artifact-1-2-3").exists());

        fs::write(tmp.path("existing.html"), b"existing report").unwrap();
        let existing = RelativePath::new("existing.html").unwrap();
        let error = directory
            .publish(&existing, "artifact-1-2-4", fs::File::open(&artifact).unwrap(), 6)
            .unwrap_err();
        assert!(error.to_string().contains("already exists"), "{error}");
        assert_eq!(fs::read(tmp.path("existing.html")).unwrap(), b"existing report");
        assert!(!tmp.path(".mmr-artifact-1-2-4").exists());
        assert!(!tmp.path(".mmr-copy-artifact-1-2-4").exists());
    }

    #[test]
    fn a_retry_finishes_before_and_after_the_link_without_a_second_copy() {
        let tmp = TestDir::new("mmr-retry-");
        let artifact = tmp.path("artifact.html");
        fs::write(&artifact, b"report").unwrap();
        let directory = Directory::open(&tmp.0).unwrap();
        let target = RelativePath::new("minutes.html").unwrap();
        let id = "artifact-1-2-3";
        directory
            .publish(&target, id, fs::File::open(&artifact).unwrap(), 6)
            .unwrap();

        // An interruption after the receipt was sealed but before the link left no target name.
        fs::remove_file(tmp.path("minutes.html")).unwrap();
        fs::write(&artifact, b"SECOND").unwrap();
        directory
            .publish(&target, id, fs::File::open(&artifact).unwrap(), 6)
            .unwrap();
        assert_eq!(fs::read(tmp.path("minutes.html")).unwrap(), b"report");
        assert!(!tmp.path(".mmr-copy-artifact-1-2-3").exists());

        // An interruption after the link left the receipt and the target as two names of one file.
        fs::write(&artifact, b"THIRD!").unwrap();
        directory
            .publish(&target, id, fs::File::open(&artifact).unwrap(), 6)
            .unwrap();
        assert_eq!(fs::read(tmp.path("minutes.html")).unwrap(), b"report");
        assert!(!tmp.path(".mmr-copy-artifact-1-2-3").exists());
        directory.clean_publication(&target, id, true).unwrap();
        assert!(!tmp.path(".mmr-artifact-1-2-3").exists());
        assert_eq!(fs::read(tmp.path("minutes.html")).unwrap(), b"report");

        // An interruption before the receipt was sealed leaves a temporary copy for cleanup.
        let unsealed = RelativePath::new("second.html").unwrap();
        let unsealed_id = "artifact-9-9-9";
        fs::write(tmp.path(".mmr-copy-artifact-9-9-9"), b"part").unwrap();
        directory.clean_publication(&unsealed, unsealed_id, false).unwrap();
        assert!(!tmp.path(".mmr-copy-artifact-9-9-9").exists());
        fs::write(&artifact, b"second").unwrap();
        directory
            .publish(&unsealed, unsealed_id, fs::File::open(&artifact).unwrap(), 6)
            .unwrap();
        assert_eq!(fs::read(tmp.path("second.html")).unwrap(), b"second");
    }

    #[test]
    fn cleanup_is_idempotent_and_refuses_unexpected_placement_links() {
        let tmp = TestDir::new("mmr-clean-");
        let artifact = tmp.path("artifact.html");
        fs::write(&artifact, b"report").unwrap();
        let directory = Directory::open(&tmp.0).unwrap();
        let target = RelativePath::new("minutes.html").unwrap();
        let id = "artifact-1-2-3";
        directory
            .publish(&target, id, fs::File::open(&artifact).unwrap(), 6)
            .unwrap();
        directory.clean_publication(&target, id, false).unwrap();
        assert!(tmp.path(".mmr-artifact-1-2-3").is_file());
        directory.clean_publication(&target, id, true).unwrap();
        assert!(!tmp.path(".mmr-artifact-1-2-3").exists());
        assert_eq!(fs::read(tmp.path("minutes.html")).unwrap(), b"report");
        directory.clean_publication(&target, id, true).unwrap();
        assert_eq!(fs::read(tmp.path("minutes.html")).unwrap(), b"report");
        let missing = RelativePath::new("missing/folder/minutes.html").unwrap();
        directory.clean_publication(&missing, id, true).unwrap();

        let receipt = tmp.path(".mmr-artifact-1-2-4");
        fs::write(&receipt, b"report").unwrap();
        fs::hard_link(&receipt, tmp.path("first-extra-name")).unwrap();
        fs::hard_link(&receipt, tmp.path("second-extra-name")).unwrap();
        let error = directory
            .clean_publication(&RelativePath::new("other.html").unwrap(), "artifact-1-2-4", true)
            .unwrap_err();
        assert!(error.to_string().contains("unexpected placement file"), "{error}");
        assert!(receipt.is_file());
    }

    #[test]
    fn parent_folders_are_made_below_the_root_and_a_missing_root_is_refused() {
        let tmp = TestDir::new("mmr-parents-");
        let directory = Directory::open(&tmp.0).unwrap();
        let report = RelativePath::new("a/b/report.html").unwrap();
        directory.ensure_relative_parents(&report).unwrap();
        assert!(tmp.path("a").is_dir());
        assert!(tmp.path("a/b").is_dir());
        directory.ensure_relative_parents(&report).unwrap();

        let missing = tmp.path("missing");
        assert!(Directory::open(&missing).is_err());
        assert!(!missing.exists());
        assert!(Directory::open_if_exists(&missing).unwrap().is_none());
        assert!(!missing.exists());
    }

    #[test]
    fn a_recording_copy_is_identical_and_never_replaces_a_same_sized_foreign_target() {
        let tmp = TestDir::new("mmr-copy-");
        let recordings = tmp.path("recordings");
        fs::create_dir(&recordings).unwrap();
        let source = recordings.join("recording.mp4");
        let original = b"recording bytes";
        fs::write(&source, original).unwrap();
        let before = fs::metadata(&source).unwrap();
        let size = before.len();
        let time = mtime(&before);
        let digest = sha256_hex(original);
        let destination = tmp.path("archive");
        fs::create_dir(&destination).unwrap();
        let files = Directory::open(&destination).unwrap();
        let target = RelativePath::new("recording.mp4").unwrap();
        let id = "artifact-1-2-3-recording";
        files
            .publish_recording(&target, id, fs::File::open(&source).unwrap(), size, time)
            .unwrap();
        let copied = fs::read(destination.join("recording.mp4")).unwrap();
        assert_eq!(sha256_hex(&copied), digest);
        files
            .publish_recording(&target, id, fs::File::open(&source).unwrap(), size, time)
            .unwrap();
        assert_eq!(
            sha256_hex(&fs::read(destination.join("recording.mp4")).unwrap()),
            digest
        );
        assert!(!destination.join(".mmr-copy-artifact-1-2-3-recording").exists());

        let changed = RelativePath::new("changed.mp4").unwrap();
        let error = files
            .publish_recording(
                &changed,
                "artifact-1-2-4-recording",
                fs::File::open(&source).unwrap(),
                size,
                time + 1.0,
            )
            .unwrap_err();
        assert!(error.to_string().contains("changed"), "{error}");
        assert!(!destination.join("changed.mp4").exists());
        assert!(!destination.join(".mmr-artifact-1-2-4-recording").exists());

        let target_path = destination.join("recording.mp4");
        fs::remove_file(&target_path).unwrap();
        fs::write(&target_path, original).unwrap();
        let error = files
            .publish_recording(&target, id, fs::File::open(&source).unwrap(), size, time)
            .unwrap_err();
        assert!(error.to_string().contains("already exists"), "{error}");
        assert_eq!(fs::read(&target_path).unwrap(), original);
        fs::write(&target_path, b"FOREIGN BYTES!!").unwrap();
        let error = files
            .publish_recording(&target, id, fs::File::open(&source).unwrap(), size, time)
            .unwrap_err();
        assert!(error.to_string().contains("already exists"), "{error}");
        assert_eq!(fs::read(&target_path).unwrap(), b"FOREIGN BYTES!!");

        files.clean_publication(&target, id, true).unwrap();
        assert!(!destination.join(".mmr-artifact-1-2-3-recording").exists());
        files.clean_publication(&target, id, true).unwrap();
        assert_eq!(fs::read(&target_path).unwrap(), b"FOREIGN BYTES!!");
        let after = fs::metadata(&source).unwrap();
        assert_eq!(sha256_hex(&fs::read(&source).unwrap()), digest);
        assert_eq!((after.len(), mtime(&after)), (size, time));
        assert_eq!(after.modified().unwrap(), before.modified().unwrap());
    }

    #[test]
    fn a_hard_linked_trusted_input_is_refused_by_link_count() {
        let tmp = TestDir::new("mmr-hard-input-");
        let secret = tmp.path("secret.txt");
        let linked = tmp.path("linked.txt");
        fs::write(&secret, b"secret").unwrap();
        std::fs::hard_link(&secret, &linked).unwrap();
        let directory = Directory::open(&tmp.0).unwrap();
        let error = directory
            .trusted_input(&RelativePath::new("linked.txt").unwrap(), 1024)
            .unwrap_err();
        assert!(error.to_string().contains("not a regular file of its own"), "{error}");
        assert_eq!(fs::read(&secret).unwrap(), b"secret");
        assert_eq!(fs::read(&linked).unwrap(), b"secret");
    }

    #[test]
    fn a_hard_linked_recording_is_refused_by_link_count() {
        let tmp = TestDir::new("mmr-hard-recording-");
        let recordings = tmp.path("recordings");
        fs::create_dir(&recordings).unwrap();
        let source = recordings.join("recording.mp4");
        let linked = recordings.join("recording-second.mp4");
        fs::write(&source, b"recording bytes").unwrap();
        std::fs::hard_link(&source, &linked).unwrap();
        let directory = Directory::open(&recordings).unwrap();
        let error = directory
            .trusted_input(&RelativePath::new("recording.mp4").unwrap(), u64::MAX)
            .unwrap_err();
        assert!(error.to_string().contains("not a regular file of its own"), "{error}");
        assert_eq!(fs::read(&source).unwrap(), b"recording bytes");
        assert_eq!(fs::read(&linked).unwrap(), b"recording bytes");
    }

    fn entry(links: u32, volume_has_hard_links: bool) -> EntryInfo {
        let mut info: BY_HANDLE_FILE_INFORMATION = unsafe { std::mem::zeroed() };
        info.nNumberOfLinks = links;
        EntryInfo {
            info,
            disk: true,
            volume_has_hard_links,
        }
    }

    #[test]
    fn a_link_count_of_zero_is_trusted_only_where_the_volume_cannot_hold_hard_links() {
        assert!(entry(1, true).single_name());
        assert!(entry(1, false).single_name());
        assert!(entry(0, false).single_name());
        assert!(!entry(0, true).single_name());
        assert!(!entry(2, true).single_name());
        assert!(!entry(2, false).single_name());
    }

    #[test]
    fn an_ntfs_folder_keeps_the_hard_link_placement() {
        let tmp = TestDir::new("mmr-volume-");
        let directory = Directory::open(&tmp.0).unwrap();
        assert!(volume_has_hard_links(directory._guards.last().unwrap()).unwrap());
        let artifact = tmp.path("artifact.html");
        fs::write(&artifact, b"report").unwrap();
        directory
            .publish(
                &RelativePath::new("minutes.html").unwrap(),
                "artifact-1-2-3",
                fs::File::open(&artifact).unwrap(),
                6,
            )
            .unwrap();
        assert!(tmp.path(".mmr-artifact-1-2-3").is_file());
    }

    fn rename(tmp: &TestDir, target: &str, source: &Path, size: u64) -> Result<()> {
        let path = RelativePath::new(target).unwrap();
        let mut source = fs::File::open(source).unwrap();
        Directory::rename_into_place(
            &path,
            &tmp.0,
            ".mmr-copy-artifact-1-2-3",
            &mut source,
            size,
            |_| Ok(()),
            None,
        )
    }

    #[test]
    fn a_rename_placement_never_replaces_a_target_and_leaves_no_receipt() {
        let tmp = TestDir::new("mmr-rename-");
        let artifact = tmp.path("artifact.html");
        fs::write(&artifact, b"report").unwrap();
        rename(&tmp, "minutes.html", &artifact, 6).unwrap();
        assert_eq!(fs::read(tmp.path("minutes.html")).unwrap(), b"report");
        assert!(!tmp.path(".mmr-copy-artifact-1-2-3").exists());
        assert!(!tmp.path(".mmr-artifact-1-2-3").exists());

        // A retry after the rename finds its own bytes in place.
        rename(&tmp, "minutes.html", &artifact, 6).unwrap();
        assert_eq!(fs::read(tmp.path("minutes.html")).unwrap(), b"report");

        // Other bytes of the same size, or another size, are someone else's file.
        fs::write(tmp.path("same-size.html"), b"REPORT").unwrap();
        let error = rename(&tmp, "same-size.html", &artifact, 6).unwrap_err();
        assert!(error.to_string().contains("already exists"), "{error}");
        assert_eq!(fs::read(tmp.path("same-size.html")).unwrap(), b"REPORT");
        fs::write(tmp.path("longer.html"), b"a longer report").unwrap();
        let error = rename(&tmp, "longer.html", &artifact, 6).unwrap_err();
        assert!(error.to_string().contains("already exists"), "{error}");
        assert_eq!(fs::read(tmp.path("longer.html")).unwrap(), b"a longer report");
        assert!(!tmp.path(".mmr-copy-artifact-1-2-3").exists());

        // The same bytes under a second name are not a file of its own.
        fs::write(tmp.path("elsewhere.html"), b"report").unwrap();
        fs::hard_link(tmp.path("elsewhere.html"), tmp.path("linked.html")).unwrap();
        let error = rename(&tmp, "linked.html", &artifact, 6).unwrap_err();
        assert!(error.to_string().contains("already exists"), "{error}");

        // A folder in the target's place is refused.
        fs::create_dir(tmp.path("folder.html")).unwrap();
        let error = rename(&tmp, "folder.html", &artifact, 6).unwrap_err();
        assert!(error.to_string().contains("already exists"), "{error}");
        assert!(tmp.path("folder.html").is_dir());
    }

    #[test]
    fn a_rename_placement_leaves_an_interrupted_copy_for_cleanup() {
        let tmp = TestDir::new("mmr-rename-retry-");
        let artifact = tmp.path("artifact.html");
        fs::write(&artifact, b"report").unwrap();
        fs::write(tmp.path(".mmr-copy-artifact-1-2-3"), b"part").unwrap();
        let error = rename(&tmp, "minutes.html", &artifact, 6).unwrap_err();
        assert!(error.to_string().contains("temporary placement copy"), "{error}");
        assert!(!tmp.path("minutes.html").exists());
        let directory = Directory::open(&tmp.0).unwrap();
        directory
            .clean_publication(&RelativePath::new("minutes.html").unwrap(), "artifact-1-2-3", false)
            .unwrap();
        assert!(!tmp.path(".mmr-copy-artifact-1-2-3").exists());
        rename(&tmp, "minutes.html", &artifact, 6).unwrap();
        assert_eq!(fs::read(tmp.path("minutes.html")).unwrap(), b"report");

        // A source that changed size is not placed, and its copy is removed.
        let error = rename(&tmp, "short.html", &artifact, 5).unwrap_err();
        assert!(error.to_string().contains("changed size"), "{error}");
        assert!(!tmp.path("short.html").exists());
        assert!(!tmp.path(".mmr-copy-artifact-1-2-3").exists());
    }

    /// Run by hand against a folder on a volume without hard links, such as Google Drive for desktop's drive:
    /// `MMR_NO_HARD_LINK_DIR=<folder> cargo test no_hard_link_volume -- --ignored`. It writes one file with a
    /// unique name of a few bytes there, reads it back as a trusted input and removes it.
    #[test]
    #[ignore = "needs a folder on a volume without hard links in MMR_NO_HARD_LINK_DIR"]
    fn a_no_hard_link_volume_takes_a_report_and_reads_it_back() {
        let folder = PathBuf::from(std::env::var("MMR_NO_HARD_LINK_DIR").expect("MMR_NO_HARD_LINK_DIR"));
        let directory = Directory::open(&folder).unwrap();
        assert!(!volume_has_hard_links(directory._guards.last().unwrap()).unwrap());
        let tmp = TestDir::new("mmr-no-hard-link-source-");
        let artifact = tmp.path("artifact.txt");
        fs::write(&artifact, b"mmr placement test").unwrap();
        let name = format!("{}.txt", unique_name("mmr-placement-test-"));
        let target = RelativePath::new(&name).unwrap();
        let id = "artifact-placement-test";
        let placed = folder.join(&name);
        assert!(!placed.exists());
        let result = directory
            .publish(&target, id, fs::File::open(&artifact).unwrap(), 18)
            .and_then(|()| directory.publish(&target, id, fs::File::open(&artifact).unwrap(), 18))
            .and_then(|()| directory.trusted_input(&target, 1024).map(|_| ()));
        let receipt = folder.join(format!(".mmr-{id}"));
        let copy = folder.join(format!(".mmr-copy-{id}"));
        let leftovers = (receipt.exists(), copy.exists());
        let content = fs::read(&placed);
        let removed = fs::remove_file(&placed);
        result.unwrap();
        assert_eq!(content.unwrap(), b"mmr placement test");
        assert_eq!(leftovers, (false, false));
        removed.unwrap();
        assert!(!placed.exists());
    }
}
