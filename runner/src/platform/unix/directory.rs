//! Directory handles for the Unix backend: opens each folder from the root down without following links,
//! and reads, publishes and cleans up files relative to the opened folder.

use std::ffi::CString;
use std::fs::{self, File};
use std::io::{self, Read, Write};
use std::os::fd::{AsRawFd, FromRawFd};
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::MetadataExt;
use std::path::{Component, Path};

use crate::error::{Context, Error, Result};
#[cfg(target_os = "macos")]
use crate::platform::TrashResult;
use crate::protocol::RelativePath;
use crate::sha256::Sha256;
#[cfg(target_os = "macos")]
use crate::sha256::sha256_reader;

use super::uid;

const DIRECTORY_FLAGS: libc::c_int = libc::O_RDONLY | libc::O_DIRECTORY | libc::O_NOFOLLOW | libc::O_CLOEXEC;
const INPUT_FLAGS: libc::c_int = libc::O_RDONLY | libc::O_NOFOLLOW | libc::O_NONBLOCK | libc::O_CLOEXEC;

/// A file stage 2 made itself: regular, with no other name (a hard link could name any file the runner can
/// read), and owned by this user.
fn trusted_file(metadata: &fs::Metadata) -> bool {
    metadata.file_type().is_file() && metadata.nlink() == 1 && metadata.uid() == uid()
}

pub struct Directory(File);

fn placement_names(id: &str, target: &CString) -> Result<(CString, CString)> {
    let receipt = CString::new(format!(".mmr-{id}")).context(|| "invalid placement receipt".into())?;
    let temporary = CString::new(format!(".mmr-copy-{id}")).context(|| "invalid placement copy".into())?;
    if target.as_bytes().eq_ignore_ascii_case(receipt.as_bytes())
        || target.as_bytes().eq_ignore_ascii_case(temporary.as_bytes())
    {
        return Err(Error::new("report path matches a temporary placement name"));
    }
    Ok((receipt, temporary))
}

fn same_file(left: &libc::stat, right: &libc::stat) -> bool {
    left.st_dev == right.st_dev && left.st_ino == right.st_ino
}

fn open_at(directory: &File, name: &[u8], flags: libc::c_int) -> io::Result<File> {
    let name = CString::new(name)?;
    // SAFETY: name is NUL-terminated, and the borrowed descriptor remains open for the call.
    let fd = unsafe { libc::openat(directory.as_raw_fd(), name.as_ptr(), flags, 0o600 as libc::c_uint) };
    if fd < 0 {
        Err(io::Error::last_os_error())
    } else {
        // SAFETY: openat returned a new descriptor owned by this caller.
        Ok(unsafe { File::from_raw_fd(fd) })
    }
}

impl Directory {
    pub(crate) fn open(path: &Path) -> Result<Self> {
        Self::walk(path, false).context(|| format!("opening a directory in {}", path.display()))
    }

    pub(crate) fn open_if_exists(path: &Path) -> Result<Option<Self>> {
        match Self::walk(path, false) {
            Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(None),
            result => result
                .map(Some)
                .context(|| format!("opening a directory in {}", path.display())),
        }
    }

    pub(crate) fn ensure(path: &Path) -> Result<Self> {
        Self::walk(path, true).context(|| format!("making a directory in {}", path.display()))
    }

    fn walk(path: &Path, create: bool) -> io::Result<Self> {
        if !path.is_absolute() {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "expected an absolute directory",
            ));
        }
        #[cfg(target_os = "macos")]
        let path_buf = if path.starts_with("/var") || path.starts_with("/tmp") {
            Path::new("/private").join(path.strip_prefix("/").expect("absolute directory"))
        } else {
            path.to_path_buf()
        };
        #[cfg(target_os = "macos")]
        let path = path_buf.as_path();
        let mut root = File::open("/")?;
        for component in path.components() {
            match component {
                Component::RootDir => {}
                Component::Normal(name) => {
                    root = match open_at(&root, name.as_bytes(), DIRECTORY_FLAGS) {
                        Err(error) if create && error.kind() == io::ErrorKind::NotFound => {
                            let name = CString::new(name.as_bytes())?;
                            // SAFETY: mkdirat receives a live parent descriptor and a NUL-terminated leaf.
                            let result = unsafe { libc::mkdirat(root.as_raw_fd(), name.as_ptr(), 0o700) };
                            if result != 0 && io::Error::last_os_error().kind() != io::ErrorKind::AlreadyExists {
                                return Err(io::Error::last_os_error());
                            }
                            open_at(&root, name.as_bytes(), DIRECTORY_FLAGS)
                        }
                        result => result,
                    }?;
                }
                _ => {
                    return Err(io::Error::new(
                        io::ErrorKind::InvalidInput,
                        "invalid directory component",
                    ));
                }
            }
        }
        Ok(Self(root))
    }

    pub(crate) fn parent_of(&self, path: &RelativePath) -> Result<(Directory, CString)> {
        self.open_parent(path)
            .context(|| format!("opening the parent of {path}"))
    }

    /// Makes the folders between the opened root and a report, one descriptor at a time without following links.
    pub(crate) fn ensure_relative_parents(&self, path: &RelativePath) -> Result<()> {
        let components: Vec<&str> = path.as_str().split('/').collect();
        let Some((_, parents)) = components.split_last() else {
            unreachable!("a validated relative path has a filename");
        };
        let mut parent = self.0.try_clone()?;
        for name in parents {
            let cname = CString::new(*name).expect("validated path");
            let next = match open_at(&parent, cname.as_bytes(), DIRECTORY_FLAGS) {
                Ok(directory) => directory,
                Err(error) if error.kind() == io::ErrorKind::NotFound => {
                    // SAFETY: mkdirat receives a live parent descriptor and a NUL-terminated leaf.
                    let result = unsafe { libc::mkdirat(parent.as_raw_fd(), cname.as_ptr(), 0o700) };
                    if result != 0 && io::Error::last_os_error().kind() != io::ErrorKind::AlreadyExists {
                        return Err(io::Error::last_os_error()).context(|| format!("making a folder for {path}"));
                    }
                    open_at(&parent, cname.as_bytes(), DIRECTORY_FLAGS)
                        .context(|| format!("opening the parent of {path}"))?
                }
                Err(error) => return Err(error).context(|| format!("opening the parent of {path}")),
            };
            parent = next;
        }
        Ok(())
    }

    fn open_parent(&self, path: &RelativePath) -> io::Result<(Directory, CString)> {
        let mut parent = self.0.try_clone()?;
        let components = path.as_str().split('/');
        let mut components = components.peekable();
        while let Some(name) = components.next() {
            if components.peek().is_none() {
                return Ok((Directory(parent), CString::new(name).expect("validated path")));
            }
            parent = open_at(&parent, name.as_bytes(), DIRECTORY_FLAGS)?;
        }
        unreachable!("a validated relative path has a filename")
    }

    fn open_file(&self, name: &CString) -> io::Result<File> {
        open_at(&self.0, name.as_bytes(), INPUT_FLAGS)
    }

    pub(crate) fn trusted_input(&self, path: &RelativePath, max_size: u64) -> Result<File> {
        let (parent, name) = self.parent_of(path)?;
        let file = parent.open_file(&name).context(|| format!("opening {path}"))?;
        let metadata = file.metadata()?;
        if !trusted_file(&metadata) || !(1..=max_size).contains(&metadata.len()) {
            return Err(Error::new(format!(
                "{path} is not a regular file of its own within the size limit"
            )));
        }
        Ok(file)
    }

    pub(crate) fn has_regular_file(&self, path: &RelativePath) -> Result<bool> {
        let (parent, name) = match self.open_parent(path) {
            Ok(found) => found,
            Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(false),
            Err(error) => return Err(error).context(|| format!("opening the parent of {path}")),
        };
        match parent.entry_stat(&name) {
            Ok(Some(info)) if info.st_mode & libc::S_IFMT == libc::S_IFREG => Ok(true),
            Ok(Some(_)) => Err(Error::new(format!("{path} is not a regular file"))),
            Ok(None) => Ok(false),
            Err(error) => Err(error).context(|| format!("reading {path}")),
        }
    }

    fn entry_stat(&self, name: &CString) -> io::Result<Option<libc::stat>> {
        let mut info = std::mem::MaybeUninit::uninit();
        // SAFETY: fstatat only writes info and borrows the directory and filename.
        let result = unsafe {
            libc::fstatat(
                self.0.as_raw_fd(),
                name.as_ptr(),
                info.as_mut_ptr(),
                libc::AT_SYMLINK_NOFOLLOW,
            )
        };
        if result == 0 {
            // SAFETY: fstatat initialized info on success.
            Ok(Some(unsafe { info.assume_init() }))
        } else {
            let error = io::Error::last_os_error();
            if error.kind() == io::ErrorKind::NotFound {
                Ok(None)
            } else {
                Err(error)
            }
        }
    }

    fn unlink(&self, name: &CString) -> io::Result<()> {
        // SAFETY: the inode is addressed by this live directory descriptor and a NUL-terminated leaf.
        let result = unsafe { libc::unlinkat(self.0.as_raw_fd(), name.as_ptr(), 0) };
        if result == 0 {
            Ok(())
        } else {
            Err(io::Error::last_os_error())
        }
    }

    fn link(&self, source: &CString, target: &CString) -> io::Result<()> {
        // SAFETY: both NUL-terminated names are relative to the live descriptor, and no symlink is followed.
        let result = unsafe {
            libc::linkat(
                self.0.as_raw_fd(),
                source.as_ptr(),
                self.0.as_raw_fd(),
                target.as_ptr(),
                0,
            )
        };
        if result == 0 {
            Ok(())
        } else {
            Err(io::Error::last_os_error())
        }
    }

    /// A receipt in the destination filesystem makes a publication retry recognizable by inode.
    /// linkat publishes atomically and fails if another writer has already made the target.
    pub(crate) fn publish(&self, path: &RelativePath, id: &str, artifact: File, size: u64) -> Result<()> {
        let mut artifact = artifact;
        self.publish_with(path, id, &mut artifact, size, |_| Ok(()), None)
    }

    /// Publishes an opened recording as a copy, checking its size and modification time again before sealing.
    pub(crate) fn publish_recording(
        &self,
        path: &RelativePath,
        id: &str,
        source: File,
        size: u64,
        mtime: f64,
    ) -> Result<()> {
        let mut source = source;
        self.publish_with(
            path,
            id,
            &mut source,
            size,
            |file| {
                let metadata = file.metadata()?;
                if metadata.len() != size || super::mtime(&metadata) != mtime {
                    return Err(Error::new("recording changed while copying it"));
                }
                Ok(())
            },
            None,
        )
    }

    /// Publishes a recording copy and checks the SHA-256 of the bytes copied before sealing.
    pub(crate) fn publish_recording_with_sha256(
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
            |file| {
                let metadata = file.metadata()?;
                if metadata.len() != size || super::mtime(&metadata) != mtime {
                    return Err(Error::new("recording changed while copying it"));
                }
                Ok(())
            },
            Some(sha256),
        )
    }

    fn publish_with(
        &self,
        path: &RelativePath,
        id: &str,
        source: &mut File,
        size: u64,
        verify: impl FnOnce(&File) -> Result<()>,
        expected_sha256: Option<&str>,
    ) -> Result<()> {
        let (parent, target) = self.parent_of(path)?;
        let (receipt, temporary) = placement_names(id, &target)?;
        let prepared = match parent.open_file(&receipt) {
            Ok(file) => file,
            Err(error) if error.kind() == io::ErrorKind::NotFound => {
                if parent.entry_stat(&target)?.is_some() {
                    return Err(Error::new(format!("{path} already exists or cannot be opened safely")));
                }
                let mut out = open_at(
                    &parent.0,
                    temporary.as_bytes(),
                    libc::O_WRONLY | libc::O_CREAT | libc::O_EXCL | libc::O_CLOEXEC,
                )?;
                let copied = (|| -> Result<()> {
                    copy_limited(source, &mut out, size, expected_sha256)?;
                    out.sync_all()?;
                    verify(source)?;
                    parent
                        .link(&temporary, &receipt)
                        .context(|| "sealing the placement receipt".into())
                })();
                let removed = parent.unlink(&temporary);
                copied?;
                removed.context(|| "removing the temporary placement copy".into())?;
                parent.open_file(&receipt)?
            }
            Err(error) => return Err(error).context(|| "opening the placement receipt".into()),
        };
        let expected = prepared.metadata()?;
        if !expected.is_file() || expected.uid() != uid() || expected.nlink() > 2 || expected.len() != size {
            return Err(Error::new("invalid placement receipt"));
        }
        match parent.link(&receipt, &target) {
            Ok(()) => Ok(()),
            Err(error) if error.kind() == io::ErrorKind::AlreadyExists => {
                let actual = parent.entry_stat(&target)?;
                if actual.is_some_and(|actual| actual.st_mode & libc::S_IFMT == libc::S_IFREG)
                    && parent
                        .open_file(&target)
                        .and_then(|file| file.metadata())
                        .is_ok_and(|actual| actual.dev() == expected.dev() && actual.ino() == expected.ino())
                {
                    Ok(())
                } else {
                    Err(Error::new(format!("{path} already exists")))
                }
            }
            Err(error) => Err(error).context(|| format!("placing {path}")),
        }
    }

    pub(crate) fn clean_publication(&self, path: &RelativePath, id: &str, remove_receipt: bool) -> Result<()> {
        let (parent, target) = match self.open_parent(path) {
            Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(()),
            result => result.context(|| format!("opening the parent of {path}"))?,
        };
        let (receipt, temporary) = placement_names(id, &target)?;
        parent.remove_placement_file(&temporary, &receipt)?;
        if remove_receipt {
            parent.remove_placement_file(&receipt, &target)?;
        }
        Ok(())
    }

    fn remove_placement_file(&self, name: &CString, known_link: &CString) -> Result<()> {
        if let Some(info) = self.entry_stat(name)? {
            let owned = info.st_mode & libc::S_IFMT == libc::S_IFREG && info.st_uid == uid();
            let linked = info.st_nlink == 2 && self.entry_stat(known_link)?.is_some_and(|link| same_file(&info, &link));
            if !owned || !(info.st_nlink == 1 || linked) {
                return Err(Error::new(format!(
                    "unexpected placement file {}",
                    name.to_string_lossy()
                )));
            }
            match self.unlink(name) {
                Ok(()) => {}
                Err(error) if error.kind() == io::ErrorKind::NotFound => {}
                Err(error) => return Err(error).context(|| format!("removing {}", name.to_string_lossy())),
            }
        }
        Ok(())
    }
}

/// Moves the opened original recording into the user's existing private `~/.Trash` with an exclusive
/// fd-relative rename. Every check has to pass; any mismatch or error is a refusal and never an unlink.
#[cfg(target_os = "macos")]
pub(crate) fn trash_recording(
    root: &str,
    filename: &str,
    expected_size: u64,
    expected_mtime: f64,
    expected_sha256: &str,
    requested_sha256: &str,
) -> TrashResult {
    let refuse = |message: String| TrashResult::Refused(message);
    let run = || -> std::result::Result<(), String> {
        let leaf = RelativePath::new(filename).map_err(|error| format!("invalid recording name: {error}"))?;
        if leaf.filename() != filename {
            return Err("expected a single recording filename".into());
        }
        let root_dir =
            Directory::open(Path::new(root)).map_err(|error| format!("opening the recordings folder: {error}"))?;
        let root_meta = root_dir
            .0
            .metadata()
            .map_err(|error| format!("reading the recordings folder: {error}"))?;
        if !root_meta.is_dir() || root_meta.uid() != uid() {
            return Err("the recordings folder is not a directory owned by this user".into());
        }
        let (parent, name) = root_dir
            .parent_of(&leaf)
            .map_err(|error| format!("opening the recording leaf: {error}"))?;
        let mut file = root_dir
            .trusted_input(&leaf, u64::MAX)
            .map_err(|error| format!("opening the recording: {error}"))?;
        let before = file
            .metadata()
            .map_err(|error| format!("reading the recording: {error}"))?;
        if before.len() != expected_size || super::mtime(&before) != expected_mtime {
            return Err("the recording does not match its saved size and modification time".into());
        }
        let mut opened = std::mem::MaybeUninit::<libc::stat>::uninit();
        // SAFETY: the file handle is open and `opened` is a valid destination.
        if unsafe { libc::fstat(file.as_raw_fd(), opened.as_mut_ptr()) } != 0 {
            return Err(format!("reading the recording handle: {}", io::Error::last_os_error()));
        }
        // SAFETY: fstat initialized the structure on success.
        let opened = unsafe { opened.assume_init() };
        if opened.st_mode & libc::S_IFMT != libc::S_IFREG || opened.st_nlink != 1 || opened.st_uid != uid() {
            return Err("the recording is not a single regular file of this user".into());
        }
        let (digest, count) = sha256_reader(&mut file).map_err(|error| format!("hashing the recording: {error}"))?;
        if count != expected_size {
            return Err("the recording changed size while it was being read".into());
        }
        let after = file
            .metadata()
            .map_err(|error| format!("reading the recording: {error}"))?;
        if after.len() != expected_size || super::mtime(&after) != expected_mtime {
            return Err("the recording changed while it was being read".into());
        }
        if !digest.eq_ignore_ascii_case(expected_sha256) || !digest.eq_ignore_ascii_case(requested_sha256) {
            return Err("the recording does not match the expected SHA-256".into());
        }
        let home = crate::config::home();
        if home.is_empty() {
            return Err("the user's home folder is unknown".into());
        }
        let trash = Directory::open(&Path::new(&home).join(".Trash"))
            .map_err(|error| format!("opening the user's Trash folder: {error}"))?;
        let trash_meta = trash
            .0
            .metadata()
            .map_err(|error| format!("reading the Trash folder: {error}"))?;
        if !trash_meta.is_dir() || trash_meta.uid() != uid() || trash_meta.mode() & 0o077 != 0 {
            return Err("the user's Trash folder is not a private directory owned by this user".into());
        }
        let original = name.to_string_lossy();
        for attempt in 1..=10_000u32 {
            let candidate = trash_candidate(&original, attempt);
            let candidate = CString::new(candidate).map_err(|_| "invalid Trash entry name".to_string())?;
            let named = parent
                .entry_stat(&name)
                .map_err(|error| format!("rechecking the recording: {error}"))?
                .ok_or_else(|| "the recording disappeared before it could be moved".to_string())?;
            if !same_file(&named, &opened)
                || named.st_mode & libc::S_IFMT != libc::S_IFREG
                || named.st_nlink != 1
                || named.st_uid != uid()
            {
                return Err("the recording changed before it could be moved".into());
            }
            // SAFETY: both names are NUL-terminated and relative to live directory descriptors, and the
            // original file handle stays open through the call.
            let result = unsafe {
                libc::renameatx_np(
                    parent.0.as_raw_fd(),
                    name.as_ptr(),
                    trash.0.as_raw_fd(),
                    candidate.as_ptr(),
                    libc::RENAME_EXCL,
                )
            };
            if result == 0 {
                return Ok(());
            }
            let error = io::Error::last_os_error();
            if error.kind() == io::ErrorKind::AlreadyExists || error.raw_os_error() == Some(libc::EEXIST) {
                continue;
            }
            return Err(format!("moving the recording to the Trash failed: {error}"));
        }
        Err("could not find a free name in the Trash".into())
    };
    match run() {
        Ok(()) => TrashResult::Trashed,
        Err(reason) => refuse(reason),
    }
}

#[cfg(target_os = "macos")]
fn trash_candidate(name: &str, attempt: u32) -> String {
    if attempt == 1 {
        return name.to_string();
    }
    let number = attempt;
    let mut candidate = match name.rsplit_once('.') {
        Some((stem, extension)) if !stem.is_empty() && !extension.is_empty() => {
            format!("{stem} {number}.{extension}")
        }
        _ => format!("{name} {number}"),
    };
    if candidate.len() > 255 {
        let suffix = match name.rsplit_once('.') {
            Some((_, extension)) if !extension.is_empty() => format!(" {number}.{extension}"),
            _ => format!(" {number}"),
        };
        let stem = match name.rsplit_once('.') {
            Some((stem, extension)) if !stem.is_empty() && !extension.is_empty() => stem,
            _ => name,
        };
        let mut shortened = stem.to_string();
        while shortened.len() + suffix.len() > 255 {
            shortened.pop();
        }
        candidate = format!("{shortened}{suffix}");
    }
    candidate
}

fn copy_limited(source: &mut File, out: &mut File, size: u64, expected_sha256: Option<&str>) -> Result<()> {
    let mut limited = (&mut *source).take(size.saturating_add(1));
    match expected_sha256 {
        None => {
            if io::copy(&mut limited, out)? != size {
                return Err(Error::new("verified artifact changed size while placing it"));
            }
        }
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
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::files::unique_name;

    #[test]
    fn an_interrupted_publication_recognizes_its_file_but_refuses_an_existing_copy() {
        let root = std::env::temp_dir().join(unique_name("mmr-placement-"));
        fs::create_dir(&root).unwrap();
        let files = Directory::open(&root).unwrap();
        let artifact = root.join("artifact");
        fs::write(&artifact, b"report").unwrap();
        let target = RelativePath::new("minutes.html").unwrap();
        assert!(
            files
                .publish(&target, ".receipt", File::open(&artifact).unwrap(), 6)
                .is_ok()
        );
        assert!(
            files
                .publish(&target, ".receipt", File::open(&artifact).unwrap(), 6)
                .is_ok()
        );
        files.clean_publication(&target, ".receipt", true).unwrap();
        assert!(
            files
                .publish(&target, ".other-receipt", File::open(&artifact).unwrap(), 6)
                .is_err()
        );
        assert_eq!(fs::read(root.join(target.as_str())).unwrap(), b"report");
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn links_in_parents_of_script_outputs_and_save_paths_are_refused() {
        use std::os::unix::fs::symlink;

        let root = std::env::temp_dir().join(unique_name("mmr-paths-"));
        fs::create_dir(&root).unwrap();
        fs::create_dir(root.join("elsewhere")).unwrap();
        let artifact = root.join("elsewhere/artifact");
        fs::write(&artifact, b"report").unwrap();
        symlink(root.join("elsewhere"), root.join("linked")).unwrap();
        let directory = Directory::open(&root).unwrap();
        assert!(Directory::open(&root.join("linked")).is_err());
        assert!(
            directory
                .trusted_input(&RelativePath::new("linked/artifact").unwrap(), 1024)
                .is_err()
        );
        assert!(
            directory
                .publish(
                    &RelativePath::new("linked/target").unwrap(),
                    ".receipt",
                    File::open(&artifact).unwrap(),
                    6
                )
                .is_err()
        );
        assert!(!root.join("elsewhere/target").exists());
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn a_link_in_place_of_an_input_is_refused() {
        use std::os::unix::fs::symlink;

        let root = std::env::temp_dir().join(unique_name("mmr-link-"));
        let job = root.join("job");
        fs::create_dir_all(&job).unwrap();
        let secret = root.join("secret.txt");
        fs::write(&secret, b"secret").unwrap();
        symlink(&secret, job.join("report.html")).unwrap();
        let directory = Directory::open(&job).unwrap();
        assert!(
            directory
                .trusted_input(&RelativePath::new("report.html").unwrap(), 1024)
                .is_err()
        );
        assert_eq!(fs::read(&secret).unwrap(), b"secret");
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn a_hard_link_in_place_of_an_input_is_refused() {
        let root = std::env::temp_dir().join(unique_name("mmr-hard-link-"));
        let job = root.join("job");
        fs::create_dir_all(&job).unwrap();
        let secret = root.join("secret.txt");
        fs::write(&secret, b"secret").unwrap();
        fs::hard_link(&secret, job.join("report.html")).unwrap();
        let directory = Directory::open(&job).unwrap();
        let error = directory
            .trusted_input(&RelativePath::new("report.html").unwrap(), 1024)
            .unwrap_err();
        assert!(error.to_string().contains("not a regular file of its own"), "{error}");
        assert_eq!(fs::read(&secret).unwrap(), b"secret");
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn a_pipe_in_place_of_an_input_is_refused_without_waiting() {
        use std::process::Command;
        use std::time::{Duration, Instant};

        let root = std::env::temp_dir().join(unique_name("mmr-pipe-"));
        let job = root.join("job");
        fs::create_dir_all(&job).unwrap();
        let made = Command::new("/usr/bin/mkfifo")
            .arg(job.join("report.html"))
            .status()
            .unwrap();
        assert!(made.success());
        let directory = Directory::open(&job).unwrap();
        let started = Instant::now();
        assert!(
            directory
                .trusted_input(&RelativePath::new("report.html").unwrap(), 1024)
                .is_err()
        );
        assert!(started.elapsed() < Duration::from_secs(5));
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn missing_folders_below_the_root_are_made_and_links_are_refused() {
        use std::os::unix::fs::symlink;

        let root = std::env::temp_dir().join(unique_name("mmr-parents-"));
        fs::create_dir(&root).unwrap();
        let files = Directory::open(&root).unwrap();
        let report = RelativePath::new("a/b/report.html").unwrap();
        files.ensure_relative_parents(&report).unwrap();
        assert!(root.join("a/b").is_dir());
        files.ensure_relative_parents(&report).unwrap();

        let elsewhere = root.join("elsewhere");
        fs::create_dir(&elsewhere).unwrap();
        symlink(&elsewhere, root.join("a/link")).unwrap();
        let linked = RelativePath::new("a/link/sub/report.html").unwrap();
        assert!(files.ensure_relative_parents(&linked).is_err());
        assert!(!elsewhere.join("sub").exists());
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn a_recording_copy_is_published_and_never_replaces_a_same_sized_foreign_file() {
        let root = std::env::temp_dir().join(unique_name("mmr-copy-"));
        let recordings = root.join("recordings");
        let destination = root.join("archive");
        fs::create_dir_all(&recordings).unwrap();
        fs::create_dir_all(destination.join("sub")).unwrap();
        let source = recordings.join("recording.mp4");
        fs::write(&source, b"recording bytes").unwrap();
        let metadata = fs::metadata(&source).unwrap();
        let size = metadata.len();
        let mtime = crate::platform::mtime(&metadata);
        let files = Directory::open(&destination).unwrap();
        let target = RelativePath::new("sub/recording.mp4").unwrap();
        let id = "artifact-1-2-3-recording";
        files
            .publish_recording(&target, id, File::open(&source).unwrap(), size, mtime)
            .unwrap();
        assert_eq!(
            fs::read(destination.join("sub/recording.mp4")).unwrap(),
            b"recording bytes"
        );
        assert_eq!(fs::read(&source).unwrap(), b"recording bytes");
        files
            .publish_recording(&target, id, File::open(&source).unwrap(), size, mtime)
            .unwrap();

        let changed = RelativePath::new("sub/changed.mp4").unwrap();
        let error = files
            .publish_recording(
                &changed,
                "artifact-1-2-4-recording",
                File::open(&source).unwrap(),
                size,
                mtime + 1.0,
            )
            .unwrap_err();
        assert!(error.to_string().contains("changed"), "{error}");
        assert!(!destination.join("sub/changed.mp4").exists());

        let target_path = destination.join("sub/recording.mp4");
        fs::remove_file(&target_path).unwrap();
        fs::write(&target_path, b"FOREIGN BYTES!!").unwrap();
        let error = files
            .publish_recording(&target, id, File::open(&source).unwrap(), size, mtime)
            .unwrap_err();
        assert!(error.to_string().contains("already exists"), "{error}");
        assert_eq!(fs::read(&target_path).unwrap(), b"FOREIGN BYTES!!");
        files.clean_publication(&target, id, true).unwrap();
        assert!(!destination.join("sub/.mmr-artifact-1-2-3-recording").exists());
        assert_eq!(fs::read(&target_path).unwrap(), b"FOREIGN BYTES!!");
        assert_eq!(fs::read(&source).unwrap(), b"recording bytes");
        let after = fs::metadata(&source).unwrap();
        assert_eq!((after.len(), crate::platform::mtime(&after)), (size, mtime));
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn an_existing_report_is_never_overwritten() {
        let root = std::env::temp_dir().join(unique_name("mmr-existing-"));
        fs::create_dir(&root).unwrap();
        let artifact = root.join("artifact");
        fs::write(&artifact, b"new report").unwrap();
        fs::write(root.join("minutes.html"), b"existing report").unwrap();
        let files = Directory::open(&root).unwrap();
        let error = files
            .publish(
                &RelativePath::new("minutes.html").unwrap(),
                "receipt",
                File::open(&artifact).unwrap(),
                10,
            )
            .unwrap_err();
        assert!(error.to_string().contains("already exists"), "{error}");
        assert_eq!(fs::read(root.join("minutes.html")).unwrap(), b"existing report");
        fs::remove_dir_all(root).unwrap();
    }
}
