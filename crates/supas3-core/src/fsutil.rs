// SPDX-License-Identifier: AGPL-3.0-or-later
//! File system helpers for operations on this computer.

use std::io;
use std::path::Path;

#[cfg(any(target_os = "linux", target_os = "macos"))]
fn is_noreplace_unsupported(errno: rustix::io::Errno) -> bool {
    matches!(
        errno,
        rustix::io::Errno::INVAL | rustix::io::Errno::NOSYS | rustix::io::Errno::OPNOTSUPP
    )
}

/// Renames `from` to `to`, failing with `AlreadyExists` if `to` exists. The
/// check and the rename are one step, so a file that appears at `to`
/// meanwhile is never replaced. A rename that only changes the case of a
/// name, on a file system that ignores case, is allowed.
///
/// On filesystems where `RENAME_NOREPLACE` is unsupported (such as some FUSE,
/// SMB, or older NFS mounts), regular files fall back strictly to atomic
/// `hard_link` + `remove_file`. If neither atomic primitive is supported (or
/// for directories), this fails closed with `ErrorKind::Unsupported` rather
/// than falling back to a non-atomic check-then-rename.
pub fn rename_no_clobber(from: &Path, to: &Path) -> io::Result<()> {
    // `to` names the same file as `from` only where case is ignored (or
    // for two links to one file, where the rename changes nothing).
    if let (Ok(source), Ok(target)) = (FileIdentity::of(from), FileIdentity::of(to)) {
        if source.volume == target.volume && source.index == target.index {
            return std::fs::rename(from, to);
        }
    }
    #[cfg(any(target_os = "linux", target_os = "macos"))]
    {
        match rustix::fs::renameat_with(
            rustix::fs::CWD,
            from,
            rustix::fs::CWD,
            to,
            rustix::fs::RenameFlags::NOREPLACE,
        ) {
            Ok(()) => Ok(()),
            Err(errno) if is_noreplace_unsupported(errno) => {
                let meta = std::fs::symlink_metadata(from)?;
                if !meta.file_type().is_file() {
                    return Err(io::Error::new(
                        io::ErrorKind::Unsupported,
                        "This filesystem does not support atomic no-overwrite folder renames",
                    ));
                }
                match std::fs::hard_link(from, to) {
                    Ok(()) => {
                        if let Err(error) = std::fs::remove_file(from) {
                            log::warn!(
                                "Destination '{}' was created atomically, but removing '{}' failed: {error}",
                                to.display(),
                                from.display()
                            );
                            return Err(error);
                        }
                        Ok(())
                    }
                    Err(error) if error.kind() == io::ErrorKind::AlreadyExists => Err(error),
                    Err(error) => Err(io::Error::new(
                        io::ErrorKind::Unsupported,
                        format!(
                            "This filesystem does not support atomic no-overwrite renames ({error})"
                        ),
                    )),
                }
            }
            Err(errno) => Err(io::Error::from(errno)),
        }
    }
    #[cfg(windows)]
    {
        // Without MOVEFILE_REPLACE_EXISTING the system refuses an existing
        // target, for files and folders alike, and leaves attributes alone.
        // Without MOVEFILE_COPY_ALLOWED it refuses another drive.
        use std::os::windows::ffi::OsStrExt as _;
        let wide =
            |path: &Path| -> Vec<u16> { path.as_os_str().encode_wide().chain(Some(0)).collect() };
        let (from, to) = (wide(from), wide(to));
        // SAFETY: both are NUL-terminated wide strings that outlive the call.
        let moved = unsafe {
            windows_sys::Win32::Storage::FileSystem::MoveFileExW(from.as_ptr(), to.as_ptr(), 0)
        };
        if moved == 0 {
            Err(io::Error::last_os_error())
        } else {
            Ok(())
        }
    }
    #[cfg(not(any(target_os = "linux", target_os = "macos", windows)))]
    {
        if to.exists() {
            return Err(io::Error::from(io::ErrorKind::AlreadyExists));
        }
        std::fs::rename(from, to)
    }
}

/// The MD5 of a file's contents, as lowercase hex: what a service reports
/// as the ETag of an object uploaded in one piece without special
/// encryption.
pub fn file_md5_hex(path: &Path) -> io::Result<String> {
    use md5::Digest as _;
    use std::io::Read as _;
    let mut file = std::fs::File::open(path)?;
    let mut hasher = md5::Md5::new();
    let mut buffer = vec![0u8; 1024 * 1024];
    loop {
        let read = file.read(&mut buffer)?;
        if read == 0 {
            break;
        }
        hasher.update(&buffer[..read]);
    }
    Ok(hasher
        .finalize()
        .iter()
        .map(|byte| format!("{byte:02x}"))
        .collect())
}

/// What tells one state of a file from another without reading it: size,
/// modification and change times, and where the file system keeps it
/// (device and inode on Unix, volume and file index on Windows). A file
/// replaced by another under the same name, or written to, has another
/// identity. The change time cannot be set by programs, so a rewrite that
/// restores the modification time is still seen.
#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct FileIdentity {
    pub size: u64,
    pub modified_nanos: u128,
    pub changed_nanos: u128,
    pub volume: u64,
    pub index: u64,
}

impl FileIdentity {
    /// The identity of the file or folder at `path`, following links.
    pub fn of(path: &Path) -> io::Result<Self> {
        #[cfg(unix)]
        {
            Ok(Self::from_stat(&rustix::fs::stat(path)?))
        }
        #[cfg(windows)]
        {
            use std::os::windows::fs::OpenOptionsExt as _;
            // Backup semantics let a folder be opened too.
            let file = std::fs::OpenOptions::new()
                .read(true)
                .custom_flags(windows_sys::Win32::Storage::FileSystem::FILE_FLAG_BACKUP_SEMANTICS)
                .open(path)?;
            Self::of_file(&file)
        }
        #[cfg(not(any(unix, windows)))]
        {
            let metadata = std::fs::metadata(path)?;
            Ok(Self {
                size: metadata.len(),
                modified_nanos: nanos(metadata.modified()?),
                changed_nanos: 0,
                volume: 0,
                index: 0,
            })
        }
    }

    /// The identity of `name` in an open folder, following links.
    pub fn in_dir(dir: &cap_std::fs::Dir, name: &std::ffi::OsStr) -> io::Result<Self> {
        #[cfg(unix)]
        {
            let stat = rustix::fs::statat(dir, name, rustix::fs::AtFlags::empty())?;
            Ok(Self::from_stat(&stat))
        }
        #[cfg(not(unix))]
        {
            let file = dir.open(name)?.into_std();
            Self::of_file(&file)
        }
    }

    #[cfg(unix)]
    pub fn of_file(file: &std::fs::File) -> io::Result<Self> {
        Ok(Self::from_stat(&rustix::fs::fstat(file)?))
    }

    #[cfg(unix)]
    fn from_stat(stat: &rustix::fs::Stat) -> Self {
        let time = |seconds: i64, nanos: i64| -> u128 {
            u128::try_from(seconds).unwrap_or(0) * 1_000_000_000
                + u128::try_from(nanos).unwrap_or(0)
        };
        #[allow(clippy::unnecessary_cast)]
        Self {
            size: stat.st_size as u64,
            modified_nanos: time(stat.st_mtime as i64, stat.st_mtime_nsec as i64),
            changed_nanos: time(stat.st_ctime as i64, stat.st_ctime_nsec as i64),
            volume: stat.st_dev as u64,
            index: stat.st_ino as u64,
        }
    }

    #[cfg(windows)]
    pub fn of_file(file: &std::fs::File) -> io::Result<Self> {
        use std::os::windows::io::AsRawHandle as _;
        use windows_sys::Win32::Storage::FileSystem::{
            FileBasicInfo, GetFileInformationByHandleEx, FILE_BASIC_INFO,
        };
        let metadata = file.metadata()?;
        let information = winx::winapi_util::file::information(file)?;
        let mut basic: FILE_BASIC_INFO = unsafe { std::mem::zeroed() };
        // SAFETY: the handle is open for the call, and the buffer is a
        // FILE_BASIC_INFO of the size given.
        let read = unsafe {
            GetFileInformationByHandleEx(
                file.as_raw_handle() as _,
                FileBasicInfo,
                (&mut basic as *mut FILE_BASIC_INFO).cast(),
                std::mem::size_of::<FILE_BASIC_INFO>() as u32,
            )
        };
        if read == 0 {
            return Err(io::Error::last_os_error());
        }
        Ok(Self {
            size: metadata.len(),
            modified_nanos: nanos(metadata.modified()?),
            // In 100-nanosecond intervals since 1601.
            changed_nanos: u128::try_from(basic.ChangeTime).unwrap_or(0) * 100,
            volume: information.volume_serial_number(),
            index: information.file_index(),
        })
    }
}

#[cfg(not(unix))]
fn nanos(time: std::time::SystemTime) -> u128 {
    time.duration_since(std::time::UNIX_EPOCH)
        .map(|elapsed| elapsed.as_nanos())
        .unwrap_or(0)
}

/// Approximate free space (in bytes) available to the current user on the
/// filesystem containing `path`. Used as an early preflight guard before
/// staging large objects on temporary disk; callers still handle `ENOSPC`.
pub fn available_disk_space(path: &Path) -> io::Result<u64> {
    #[cfg(unix)]
    {
        let stat = rustix::fs::statvfs(path)?;
        let block_size = if stat.f_frsize > 0 {
            stat.f_frsize
        } else {
            stat.f_bsize
        };
        #[allow(clippy::unnecessary_cast)]
        Ok((stat.f_bavail as u64).saturating_mul(block_size as u64))
    }
    #[cfg(windows)]
    {
        use std::os::windows::ffi::OsStrExt as _;
        let wide: Vec<u16> = path.as_os_str().encode_wide().chain(Some(0)).collect();
        let mut free_bytes_available = 0u64;
        // SAFETY: `wide` is NUL-terminated and outlives the call; output
        // pointer is valid and aligned.
        let ok = unsafe {
            windows_sys::Win32::Storage::FileSystem::GetDiskFreeSpaceExW(
                wide.as_ptr(),
                &mut free_bytes_available,
                std::ptr::null_mut(),
                std::ptr::null_mut(),
            )
        };
        if ok == 0 {
            Err(io::Error::last_os_error())
        } else {
            Ok(free_bytes_available)
        }
    }
    #[cfg(not(any(unix, windows)))]
    {
        let _ = path;
        Err(io::Error::new(
            io::ErrorKind::Unsupported,
            "Disk space queries are not supported on this platform",
        ))
    }
}

/// Stable directory identity (`(volume, index)` = device/inode on Unix,
/// volume serial + file index on Windows). Unlike [`FileIdentity`], this omits
/// size and timestamps because adding or modifying files inside a directory
/// updates its metadata without replacing the directory itself.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, serde::Serialize, serde::Deserialize)]
pub struct FolderIdentity {
    pub volume: u64,
    pub index: u64,
}

/// Rejects relative path traversal / dot segments (`"."` / `".."`) even when
/// trailing (e.g. `/tmp/sym/.`, which POSIX `lstat` resolves through `sym`),
/// and strips non-root trailing separators so `O_NOFOLLOW` / reparse-point
/// checks always apply to the leaf entry itself.
fn normalize_folder_path_strict(path: &Path) -> io::Result<std::path::PathBuf> {
    if !path.is_absolute() || path.as_os_str().len() > 4096 {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "Choose an absolute local folder path.",
        ));
    }
    #[cfg(unix)]
    {
        use std::os::unix::ffi::OsStrExt as _;
        for seg in path.as_os_str().as_bytes().split(|&b| b == b'/') {
            if seg == b"." || seg == b".." {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidInput,
                    "Choose a direct absolute local folder path without '.' or '..' segments.",
                ));
            }
        }
    }
    #[cfg(windows)]
    {
        use std::os::windows::ffi::OsStrExt as _;
        let units: Vec<u16> = path.as_os_str().encode_wide().collect();
        for seg in units.split(|&u| u == b'/' as u16 || u == b'\\' as u16) {
            if seg == [b'.' as u16] || seg == [b'.' as u16, b'.' as u16] {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidInput,
                    "Choose a direct absolute local folder path without '.' or '..' segments.",
                ));
            }
        }
    }
    let mut normalized = std::path::PathBuf::new();
    for comp in path.components() {
        match comp {
            std::path::Component::CurDir | std::path::Component::ParentDir => {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidInput,
                    "Choose a direct absolute local folder path without '.' or '..' segments.",
                ));
            }
            other => normalized.push(other),
        }
    }
    Ok(normalized)
}

/// Validates that `path` is an absolute path to a real, non-symlink directory,
/// opens it directly without following a leaf symlink or Windows reparse point,
/// verifies its canonical path still resolves to the exact opened directory
/// handle, and returns `(canonical_path, open_dir_handle, FolderIdentity)`.
pub fn open_verified_folder(
    path: &Path,
) -> io::Result<(std::path::PathBuf, std::fs::File, FolderIdentity)> {
    let normalized = normalize_folder_path_strict(path)?;
    // Open the leaf directly with O_NOFOLLOW / FILE_FLAG_OPEN_REPARSE_POINT
    // BEFORE canonicalizing so trailing slashes or concurrent leaf swaps cannot
    // bypass symlink/junction rejection.
    let file = open_directory_nofollow(&normalized)?;
    let file_id = FileIdentity::of_file(&file)?;
    if file_id.volume == 0 && file_id.index == 0 {
        return Err(io::Error::new(
            io::ErrorKind::Unsupported,
            "This filesystem does not expose a verifiable folder identity.",
        ));
    }
    let canonical = std::fs::canonicalize(&normalized)?;
    let canonical_id = FileIdentity::of(&canonical)?;
    if canonical_id != file_id {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "Local folder changed while verifying its path.",
        ));
    }
    let identity = FolderIdentity {
        volume: file_id.volume,
        index: file_id.index,
    };
    Ok((canonical, file, identity))
}

/// Inspects a local directory and returns its canonical path and verifiable
/// [`FolderIdentity`] without leaving a handle open.
pub fn inspect_local_folder(path: &Path) -> io::Result<(std::path::PathBuf, FolderIdentity)> {
    let (canonical, _file, identity) = open_verified_folder(path)?;
    Ok((canonical, identity))
}

fn open_directory_nofollow(path: &Path) -> io::Result<std::fs::File> {
    #[cfg(unix)]
    {
        let fd = rustix::fs::open(
            path,
            rustix::fs::OFlags::RDONLY
                | rustix::fs::OFlags::DIRECTORY
                | rustix::fs::OFlags::NOFOLLOW
                | rustix::fs::OFlags::CLOEXEC,
            rustix::fs::Mode::empty(),
        )
        .map_err(io::Error::from)?;
        Ok(std::fs::File::from(fd))
    }
    #[cfg(windows)]
    {
        use std::os::windows::fs::{MetadataExt as _, OpenOptionsExt as _};
        // Omit FILE_SHARE_DELETE so `cap_std::fs::Dir` can rely on the opened
        // directory handle staying pinned against rename/delete while scanning.
        let file = std::fs::OpenOptions::new()
            .read(true)
            .share_mode(
                windows_sys::Win32::Storage::FileSystem::FILE_SHARE_READ
                    | windows_sys::Win32::Storage::FileSystem::FILE_SHARE_WRITE,
            )
            .custom_flags(
                windows_sys::Win32::Storage::FileSystem::FILE_FLAG_BACKUP_SEMANTICS
                    | windows_sys::Win32::Storage::FileSystem::FILE_FLAG_OPEN_REPARSE_POINT,
            )
            .open(path)?;
        let meta = file.metadata()?;
        if !meta.is_dir()
            || meta.file_type().is_symlink()
            || (meta.file_attributes()
                & windows_sys::Win32::Storage::FileSystem::FILE_ATTRIBUTE_REPARSE_POINT
                != 0)
        {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "Choose a real local folder, not a symlink or junction.",
            ));
        }
        Ok(file)
    }
    #[cfg(not(any(unix, windows)))]
    {
        let meta = std::fs::symlink_metadata(path)?;
        if !meta.is_dir() || meta.file_type().is_symlink() {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "Choose a real local folder, not a symlink.",
            ));
        }
        std::fs::File::open(path)
    }
}

/// Error returned by [`read_bounded_file`] so callers can distinguish missing
/// files, oversized files, non-regular files, and I/O errors without buffering
/// unbounded input in memory.
#[derive(Debug)]
pub enum BoundedReadError {
    NotFound,
    NotRegularFile,
    TooLarge { max_bytes: usize },
    Io(io::Error),
}

impl std::fmt::Display for BoundedReadError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::NotFound => f.write_str("File not found."),
            Self::NotRegularFile => f.write_str("Only regular files are supported."),
            Self::TooLarge { max_bytes } => {
                write!(
                    f,
                    "File exceeds the maximum allowed size of {max_bytes} bytes."
                )
            }
            Self::Io(err) => write!(f, "{err}"),
        }
    }
}

/// Opens a regular file without blocking on Unix FIFOs and reads at most
/// `max_bytes`, failing closed without unbounded allocation if the file is not
/// a regular file or grows past `max_bytes`.
pub fn read_bounded_file(
    path: &Path,
    max_bytes: usize,
) -> std::result::Result<Vec<u8>, BoundedReadError> {
    use std::io::Read as _;

    let file = {
        #[cfg(unix)]
        {
            match rustix::fs::open(
                path,
                rustix::fs::OFlags::RDONLY
                    | rustix::fs::OFlags::NONBLOCK
                    | rustix::fs::OFlags::CLOEXEC,
                rustix::fs::Mode::empty(),
            ) {
                Ok(fd) => std::fs::File::from(fd),
                Err(errno) => {
                    let err = io::Error::from(errno);
                    return Err(if err.kind() == io::ErrorKind::NotFound {
                        BoundedReadError::NotFound
                    } else {
                        BoundedReadError::Io(err)
                    });
                }
            }
        }
        #[cfg(windows)]
        {
            use std::os::windows::fs::OpenOptionsExt as _;
            use std::os::windows::io::AsRawHandle as _;

            // Non-blocking metadata pre-check rejects directories and obvious
            // non-files before opening handles (preventing blocking opens on
            // named pipes or console devices).
            match std::fs::metadata(path) {
                Ok(pre_meta) if !pre_meta.file_type().is_file() => {
                    return Err(BoundedReadError::NotRegularFile);
                }
                Ok(_) => {}
                Err(err) if err.kind() == io::ErrorKind::NotFound => {
                    return Err(BoundedReadError::NotFound);
                }
                Err(err) => return Err(BoundedReadError::Io(err)),
            }

            let file = match std::fs::OpenOptions::new()
                .read(true)
                .custom_flags(windows_sys::Win32::Storage::FileSystem::FILE_FLAG_BACKUP_SEMANTICS)
                .open(path)
            {
                Ok(file) => file,
                Err(err) if err.kind() == io::ErrorKind::NotFound => {
                    return Err(BoundedReadError::NotFound);
                }
                Err(err) => return Err(BoundedReadError::Io(err)),
            };
            let handle = file.as_raw_handle() as windows_sys::Win32::Foundation::HANDLE;
            // SAFETY: `file` owns a live Win32 handle for the duration of this call.
            let file_type = unsafe { windows_sys::Win32::Storage::FileSystem::GetFileType(handle) };
            if file_type != windows_sys::Win32::Storage::FileSystem::FILE_TYPE_DISK {
                return Err(BoundedReadError::NotRegularFile);
            }
            file
        }
        #[cfg(not(any(unix, windows)))]
        {
            match std::fs::File::open(path) {
                Ok(file) => file,
                Err(err) if err.kind() == io::ErrorKind::NotFound => {
                    return Err(BoundedReadError::NotFound);
                }
                Err(err) => return Err(BoundedReadError::Io(err)),
            }
        }
    };

    let meta = file.metadata().map_err(BoundedReadError::Io)?;
    if !meta.file_type().is_file() {
        return Err(BoundedReadError::NotRegularFile);
    }
    if meta.len() > max_bytes as u64 {
        return Err(BoundedReadError::TooLarge { max_bytes });
    }

    let limit = (max_bytes as u64).saturating_add(1);
    let initial_cap = usize::try_from(meta.len())
        .unwrap_or(max_bytes)
        .min(max_bytes)
        .min(64 * 1024);
    let mut bytes = Vec::with_capacity(initial_cap);
    file.take(limit)
        .read_to_end(&mut bytes)
        .map_err(BoundedReadError::Io)?;
    if bytes.len() > max_bytes {
        return Err(BoundedReadError::TooLarge { max_bytes });
    }
    Ok(bytes)
}

#[cfg(test)]
mod tests {
    use super::{available_disk_space, rename_no_clobber, FileIdentity};

    #[test]
    fn available_disk_space_and_of_file_report_valid_values() {
        let dir = tempfile::tempdir().unwrap();
        assert!(available_disk_space(dir.path()).unwrap() > 0);
        let path = dir.path().join("sample.bin");
        std::fs::write(&path, b"hello").unwrap();
        let file = std::fs::File::open(&path).unwrap();
        assert_eq!(
            FileIdentity::of_file(&file).unwrap(),
            FileIdentity::of(&path).unwrap()
        );
    }

    #[test]
    fn md5_of_a_file() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("a.txt");
        std::fs::write(&path, b"hello").unwrap();
        assert_eq!(
            super::file_md5_hex(&path).unwrap(),
            "5d41402abc4b2a76b9719d911017c592"
        );
    }

    #[test]
    fn a_rewritten_or_replaced_file_has_another_identity() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("a.txt");
        std::fs::write(&path, b"one").unwrap();
        let first = FileIdentity::of(&path).unwrap();
        assert_eq!(FileIdentity::of(&path).unwrap(), first);
        std::fs::write(&path, b"three").unwrap();
        assert_ne!(FileIdentity::of(&path).unwrap(), first);
        let other = dir.path().join("b.txt");
        std::fs::write(&other, b"three").unwrap();
        let before = FileIdentity::of(&path).unwrap();
        std::fs::rename(&other, &path).unwrap();
        assert_ne!(FileIdentity::of(&path).unwrap().index, before.index);
    }

    #[test]
    fn renames_files_and_folders_but_never_replaces() {
        let dir = tempfile::tempdir().unwrap();
        let a = dir.path().join("a.txt");
        let b = dir.path().join("b.txt");
        std::fs::write(&a, b"a").unwrap();
        rename_no_clobber(&a, &b).unwrap();
        assert!(!a.exists());
        assert_eq!(std::fs::read(&b).unwrap(), b"a");

        // An existing file is not replaced, and the source stays.
        let c = dir.path().join("c.txt");
        std::fs::write(&c, b"c").unwrap();
        assert!(rename_no_clobber(&c, &b).is_err());
        assert_eq!(std::fs::read(&b).unwrap(), b"a");
        assert_eq!(std::fs::read(&c).unwrap(), b"c");

        // Folders: renamed, and never onto an existing folder.
        let one = dir.path().join("one");
        let two = dir.path().join("two");
        std::fs::create_dir(&one).unwrap();
        std::fs::write(one.join("inside"), b"x").unwrap();
        rename_no_clobber(&one, &two).unwrap();
        assert!(two.join("inside").exists());
        let three = dir.path().join("three");
        std::fs::create_dir(&three).unwrap();
        assert!(rename_no_clobber(&two, &three).is_err());
        assert!(two.join("inside").exists());
    }

    #[test]
    fn open_verified_folder_detects_replacement_and_rejects_symlinks() {
        let root = tempfile::tempdir().unwrap();
        let target = root.path().join("sync-root");
        std::fs::create_dir(&target).unwrap();
        let (canonical, first_handle, first_id) = super::open_verified_folder(&target).unwrap();
        assert!(canonical.is_absolute());

        // Adding a file inside the directory must NOT change FolderIdentity.
        std::fs::write(target.join("a.txt"), b"hello").unwrap();
        let (_, second_handle, same_id) = super::open_verified_folder(&target).unwrap();
        assert_eq!(first_id, same_id);
        drop(second_handle);
        // On Windows, the open directory handle omits FILE_SHARE_DELETE so the
        // directory stays pinned until the handle is closed.
        #[cfg(windows)]
        assert!(std::fs::remove_dir_all(&target).is_err());
        drop(first_handle);

        // Replacing the directory with a different directory changes FolderIdentity.
        let replacement = root.path().join("replacement");
        std::fs::create_dir(&replacement).unwrap();
        std::fs::remove_dir_all(&target).unwrap();
        std::fs::rename(&replacement, &target).unwrap();
        let (_, replaced_handle, replaced_id) = super::open_verified_folder(&target).unwrap();
        assert_ne!(first_id, replaced_id);
        drop(replaced_handle);

        // Symlinked folder is rejected.
        #[cfg(unix)]
        {
            let link = root.path().join("symlink-folder");
            std::os::unix::fs::symlink(&target, &link).unwrap();
            assert!(super::open_verified_folder(&link).is_err());
            // Trailing slash and trailing `/.` must NOT bypass leaf symlink rejection.
            let with_slash = std::path::PathBuf::from(format!("{}/", link.display()));
            let with_dot = std::path::PathBuf::from(format!("{}/.", link.display()));
            let with_parent = root.path().join("sync-root/../sync-root");
            assert!(super::open_verified_folder(&with_slash).is_err());
            assert!(super::open_verified_folder(&with_dot).is_err());
            assert!(super::open_verified_folder(&with_parent).is_err());
        }
    }

    #[test]
    fn read_bounded_file_enforces_limit_and_rejects_directories() {
        let root = tempfile::tempdir().unwrap();
        let file = root.path().join("payload.json");
        std::fs::write(&file, b"1234567890").unwrap();

        assert_eq!(super::read_bounded_file(&file, 10).unwrap(), b"1234567890");
        assert!(matches!(
            super::read_bounded_file(&file, 9),
            Err(super::BoundedReadError::TooLarge { max_bytes: 9 })
        ));
        assert!(matches!(
            super::read_bounded_file(root.path(), 1024),
            Err(super::BoundedReadError::NotRegularFile)
        ));
        assert!(matches!(
            super::read_bounded_file(&root.path().join("missing.json"), 1024),
            Err(super::BoundedReadError::NotFound)
        ));
    }
}
