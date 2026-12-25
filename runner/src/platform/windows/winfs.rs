//! Windows file checks that do not follow links: entry metadata, plain copies and tree identities.

use std::fs::{self, File, OpenOptions};
use std::io::{self, Read, Write};
use std::os::windows::fs::OpenOptionsExt;
use std::os::windows::io::AsRawHandle;
use std::path::{Component, Path, PathBuf, Prefix};

use windows_sys::Win32::Foundation::HANDLE;
use windows_sys::Win32::Storage::FileSystem::{
    BY_HANDLE_FILE_INFORMATION, FILE_ATTRIBUTE_DIRECTORY, FILE_ATTRIBUTE_REPARSE_POINT, FILE_FLAG_BACKUP_SEMANTICS,
    FILE_FLAG_OPEN_REPARSE_POINT, FILE_GENERIC_READ, FILE_READ_ATTRIBUTES, FILE_SHARE_DELETE, FILE_SHARE_READ,
    FILE_SHARE_WRITE, FILE_TYPE_DISK, GetFileInformationByHandle, GetFileType,
};

use crate::error::{Context, Error, Result};

pub(crate) struct FileInfo {
    pub(crate) attributes: u32,
    pub(crate) size: u64,
    pub(crate) links: u32,
    pub(crate) mtime: u64,
    pub(crate) file_id: String,
    pub(crate) disk: bool,
}

impl FileInfo {
    pub(crate) fn is_dir(&self) -> bool {
        self.disk
            && self.attributes & FILE_ATTRIBUTE_REPARSE_POINT == 0
            && self.attributes & FILE_ATTRIBUTE_DIRECTORY != 0
    }

    pub(crate) fn is_reparse(&self) -> bool {
        self.attributes & FILE_ATTRIBUTE_REPARSE_POINT != 0
    }

    pub(crate) fn is_regular(&self) -> bool {
        self.disk
            && self.attributes & FILE_ATTRIBUTE_REPARSE_POINT == 0
            && self.attributes & FILE_ATTRIBUTE_DIRECTORY == 0
    }
}

fn open_info(path: &Path) -> io::Result<File> {
    OpenOptions::new()
        .access_mode(FILE_READ_ATTRIBUTES)
        .share_mode(FILE_SHARE_READ | FILE_SHARE_WRITE | FILE_SHARE_DELETE)
        .custom_flags(FILE_FLAG_BACKUP_SEMANTICS | FILE_FLAG_OPEN_REPARSE_POINT)
        .open(path)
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

fn info_from(file: &File, info: BY_HANDLE_FILE_INFORMATION) -> FileInfo {
    let mtime = ((info.ftLastWriteTime.dwHighDateTime as u64) << 32) | info.ftLastWriteTime.dwLowDateTime as u64;
    let size = ((info.nFileSizeHigh as u64) << 32) | info.nFileSizeLow as u64;
    FileInfo {
        attributes: info.dwFileAttributes,
        size,
        links: info.nNumberOfLinks,
        mtime,
        file_id: format!(
            "{:08x}:{:08x}{:08x}",
            info.dwVolumeSerialNumber, info.nFileIndexHigh, info.nFileIndexLow
        ),
        disk: file_type(file) == FILE_TYPE_DISK,
    }
}

/// Reads an entry's attributes without following a link in its place.
pub(crate) fn info_of(path: &Path) -> Result<FileInfo> {
    let file = open_info(path).context(|| format!("reading {}", path.display()))?;
    let info = file_info(&file).context(|| format!("reading {}", path.display()))?;
    Ok(info_from(&file, info))
}

pub(crate) fn is_local_drive_path(path: &Path) -> bool {
    let mut components = path.components();
    matches!(
        components.next(),
        Some(Component::Prefix(prefix)) if matches!(prefix.kind(), Prefix::Disk(_))
    ) && matches!(components.next(), Some(Component::RootDir))
}

pub(crate) fn canonical_local(path: &Path) -> Result<PathBuf> {
    if !is_local_drive_path(path) {
        return Err(Error::new(format!(
            "{} is not a local absolute drive path",
            path.display()
        )));
    }
    let info = info_of(path)?;
    if info.is_reparse() {
        return Err(Error::new(format!("{} is a link", path.display())));
    }
    let canonical = fs::canonicalize(path).context(|| format!("resolving {}", path.display()))?;
    let plain = super::plain_path(canonical)?;
    if !is_local_drive_path(&plain) {
        return Err(Error::new(format!(
            "{} is not a local absolute drive path",
            plain.display()
        )));
    }
    Ok(plain)
}

fn open_regular_read(source: &Path, refuse_links: bool) -> Result<(File, FileInfo)> {
    let file = OpenOptions::new()
        .access_mode(FILE_GENERIC_READ | FILE_READ_ATTRIBUTES)
        .share_mode(FILE_SHARE_READ | FILE_SHARE_WRITE | FILE_SHARE_DELETE)
        .custom_flags(FILE_FLAG_OPEN_REPARSE_POINT)
        .open(source)
        .context(|| format!("opening {}", source.display()))?;
    let raw = file_info(&file).context(|| format!("reading {}", source.display()))?;
    let info = info_from(&file, raw);
    if !info.disk || info.is_reparse() || info.attributes & FILE_ATTRIBUTE_DIRECTORY != 0 {
        return Err(Error::new(format!("{} is not a plain regular file", source.display())));
    }
    if refuse_links && info.links != 1 {
        return Err(Error::new(format!(
            "{} is a hard link with {} links",
            source.display(),
            info.links
        )));
    }
    Ok((file, info))
}

/// Copies one regular file without following a link, creating the target exclusively.
pub(crate) fn copy_file(source: &Path, target: &Path, refuse_links: bool) -> Result<u64> {
    let (mut input, info) = open_regular_read(source, refuse_links)?;
    let mut output = OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(target)
        .context(|| format!("creating {}", target.display()))?;
    let copied = io::copy(&mut input, &mut output)
        .context(|| format!("copying {} to {}", source.display(), target.display()))?;
    output.flush().context(|| format!("writing {}", target.display()))?;
    if copied != info.size {
        return Err(Error::new(format!(
            "{} changed size while copying ({copied} of {} bytes)",
            source.display(),
            info.size
        )));
    }
    Ok(copied)
}

/// Copies a file or folder tree without following links, skipping entries `skip` names.
pub(crate) fn copy_tree<F>(source: &Path, target: &Path, refuse_links: bool, skip: &F) -> Result<()>
where
    F: Fn(&Path, &Path) -> bool,
{
    fn walk<F>(source: &Path, target: &Path, relative: &Path, refuse_links: bool, skip: &F) -> Result<()>
    where
        F: Fn(&Path, &Path) -> bool,
    {
        let info = info_of(source)?;
        if info.is_reparse() {
            return Err(Error::new(format!(
                "refusing to copy through the link {}",
                source.display()
            )));
        }
        if info.is_dir() {
            fs::create_dir(target).context(|| format!("creating {}", target.display()))?;
            let mut entries: Vec<_> = fs::read_dir(source)
                .context(|| format!("reading {}", source.display()))?
                .collect::<io::Result<Vec<_>>>()
                .context(|| format!("reading {}", source.display()))?;
            entries.sort_by_key(|entry| entry.file_name());
            for entry in entries {
                let name = entry.file_name();
                let child_source = source.join(&name);
                let child_target = target.join(&name);
                let child_relative = relative.join(&name);
                if skip(&child_source, &child_relative) {
                    continue;
                }
                walk(&child_source, &child_target, &child_relative, refuse_links, skip)?;
            }
            Ok(())
        } else if info.is_regular() {
            if refuse_links && info.links != 1 {
                return Err(Error::new(format!(
                    "{} is a hard link with {} links",
                    source.display(),
                    info.links
                )));
            }
            copy_file(source, target, refuse_links).map(|_| ())
        } else {
            Err(Error::new(format!("{} is not a disk file or folder", source.display())))
        }
    }
    walk(source, target, Path::new(""), refuse_links, skip)
}

/// A stable description of a file or folder tree from sizes, times and file identities.
pub(crate) fn tree_identity<F>(source: &Path, refuse_links: bool, skip: &F) -> Result<String>
where
    F: Fn(&Path, &Path) -> bool,
{
    fn walk<F>(source: &Path, relative: &Path, refuse_links: bool, out: &mut String, skip: &F) -> Result<()>
    where
        F: Fn(&Path, &Path) -> bool,
    {
        let info = info_of(source)?;
        if info.is_reparse() {
            return Err(Error::new(format!("{} is a link", source.display())));
        }
        let kind = if info.is_dir() {
            "d"
        } else if info.is_regular() {
            "f"
        } else {
            return Err(Error::new(format!("{} is not a disk file or folder", source.display())));
        };
        if refuse_links && kind == "f" && info.links != 1 {
            return Err(Error::new(format!(
                "{} is a hard link with {} links",
                source.display(),
                info.links
            )));
        }
        out.push_str(&format!(
            "{}\t{kind}\t{}\t{}\t{}\n",
            relative.to_string_lossy(),
            info.size,
            info.mtime,
            info.file_id
        ));
        if info.is_dir() {
            let mut entries: Vec<_> = fs::read_dir(source)
                .context(|| format!("reading {}", source.display()))?
                .collect::<io::Result<Vec<_>>>()
                .context(|| format!("reading {}", source.display()))?;
            entries.sort_by_key(|entry| entry.file_name());
            for entry in entries {
                let name = entry.file_name();
                let child = source.join(&name);
                let child_relative = relative.join(&name);
                if skip(&child, &child_relative) {
                    continue;
                }
                walk(&child, &child_relative, refuse_links, out, skip)?;
            }
        }
        Ok(())
    }
    let mut out = String::new();
    walk(source, Path::new("."), refuse_links, &mut out, skip)?;
    Ok(out)
}

/// Reads up to `max` bytes of a regular file without following a link.
pub(crate) fn read_prefix(source: &Path, max: usize) -> Result<Vec<u8>> {
    let (file, _) = open_regular_read(source, false)?;
    let mut bytes = Vec::new();
    file.take(max as u64)
        .read_to_end(&mut bytes)
        .context(|| format!("reading {}", source.display()))?;
    Ok(bytes)
}
