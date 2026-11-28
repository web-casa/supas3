// SPDX-License-Identifier: AGPL-3.0-or-later
//! Configurable staging directory for temporary files used by large-object
//! workflows (cross-connection fallback staging, URL imports, and folder sync
//! snapshots).
//!
//! Same-filesystem atomic files (credentials, transfer/sync journals, and
//! download `.part` files) never use this directory.
//!
//! Security model: every staging file is created, reopened, space-checked, and
//! unlinked relative to an opened directory handle validated without following
//! symlinks along the configured path (eliminating final-component and ancestor
//! symlink swaps between validation and creation).

use crate::error::{AppError, Result};
use crate::fsutil::FileIdentity;
use std::io;
use std::path::{Component, Path, PathBuf};

/// Safety headroom reserved above staged object size when checking temp disk.
pub const TEMP_DISK_MARGIN_BYTES: u64 = 64 * 1024 * 1024;

/// Default directory when no custom staging directory is configured.
pub fn default_staging_dir() -> PathBuf {
    std::env::temp_dir()
}

/// Normalizes macOS root-level read-only system symlinks (`/var` -> `/private/var`,
/// `/tmp` -> `/private/tmp`) so strict no-follow ancestor traversal still accepts
/// standard system temporary paths while rejecting all user-controlled symlinks.
fn normalize_system_prefix(path: &Path) -> PathBuf {
    #[cfg(target_os = "macos")]
    {
        for (link, target) in [("/var", "/private/var"), ("/tmp", "/private/tmp")] {
            if let Ok(rest) = path.strip_prefix(link) {
                return Path::new(target).join(rest);
            }
        }
    }
    path.to_path_buf()
}

fn check_basic_path(path: &Path) -> Result<PathBuf> {
    if path.as_os_str().is_empty() {
        return Err(AppError::ConfigError(
            "Choose an existing folder for the staging directory.".into(),
        ));
    }
    if !path.is_absolute()
        || path
            .components()
            .any(|part| matches!(part, Component::ParentDir))
    {
        return Err(AppError::ConfigError(format!(
            "Staging directory must be an absolute path without parent segments: {}",
            path.display()
        )));
    }
    Ok(normalize_system_prefix(path))
}

#[cfg(any(target_os = "linux", target_os = "macos"))]
fn open_verified_dir(path: &Path) -> Result<rustix::fd::OwnedFd> {
    use rustix::fs::{openat, Mode, OFlags, CWD};
    let mut dir = openat(
        CWD,
        "/",
        OFlags::RDONLY | OFlags::DIRECTORY | OFlags::CLOEXEC,
        Mode::empty(),
    )
    .map_err(|errno| AppError::IoError(format!("Cannot open root directory: {errno}")))?;

    let mut walked = PathBuf::from("/");
    for component in path.components() {
        match component {
            Component::RootDir | Component::CurDir => continue,
            Component::Normal(segment) => {
                walked.push(segment);
                dir = openat(
                    &dir,
                    segment,
                    OFlags::RDONLY | OFlags::DIRECTORY | OFlags::NOFOLLOW | OFlags::CLOEXEC,
                    Mode::empty(),
                )
                .map_err(|errno| match errno {
                    rustix::io::Errno::LOOP => AppError::ConfigError(format!(
                        "Staging directory path '{}' contains a symbolic link at '{}'. Choose a direct non-symlink folder path.",
                        path.display(),
                        walked.display()
                    )),
                    rustix::io::Errno::NOTDIR => AppError::ConfigError(format!(
                        "Staging path '{}' is not a directory.",
                        path.display()
                    )),
                    other => AppError::IoError(format!(
                        "Cannot access staging directory '{}': {}",
                        path.display(),
                        io::Error::from(other)
                    )),
                })?;
            }
            Component::ParentDir | Component::Prefix(_) => {
                return Err(AppError::ConfigError(format!(
                    "Staging directory must be an absolute path without parent segments: {}",
                    path.display()
                )));
            }
        }
    }
    Ok(dir)
}

#[cfg(not(any(target_os = "linux", target_os = "macos")))]
fn open_verified_dir(path: &Path) -> Result<cap_std::fs::Dir> {
    let mut walked = PathBuf::new();
    for component in path.components() {
        match component {
            Component::Prefix(prefix) => walked.push(prefix.as_os_str()),
            Component::RootDir => walked.push(component.as_os_str()),
            Component::CurDir => continue,
            Component::Normal(segment) => {
                walked.push(segment);
                let meta = std::fs::symlink_metadata(&walked).map_err(|error| {
                    AppError::IoError(format!(
                        "Cannot access staging directory '{}': {error}",
                        path.display()
                    ))
                })?;
                if meta.file_type().is_symlink() {
                    return Err(AppError::ConfigError(format!(
                        "Staging directory path '{}' contains a symbolic link at '{}'. Choose a direct non-symlink folder path.",
                        path.display(),
                        walked.display()
                    )));
                }
                if !meta.is_dir() {
                    return Err(AppError::ConfigError(format!(
                        "Staging path '{}' is not a directory.",
                        path.display()
                    )));
                }
            }
            Component::ParentDir => {
                return Err(AppError::ConfigError(format!(
                    "Staging directory must be an absolute path without parent segments: {}",
                    path.display()
                )));
            }
        }
    }
    cap_std::fs::Dir::open_ambient_dir(path, cap_std::ambient_authority()).map_err(|error| {
        AppError::IoError(format!(
            "Cannot access staging directory '{}': {error}",
            path.display()
        ))
    })
}

/// Private temporary file created and managed relative to a verified staging
/// directory handle, automatically removed on drop.
pub struct StagingFile {
    file: Option<std::fs::File>,
    #[cfg(any(target_os = "linux", target_os = "macos"))]
    dir: rustix::fd::OwnedFd,
    #[cfg(not(any(target_os = "linux", target_os = "macos")))]
    dir: cap_std::fs::Dir,
    name: String,
    path: PathBuf,
    volume: u64,
    index: u64,
}

impl StagingFile {
    pub fn path(&self) -> &Path {
        &self.path
    }

    pub fn as_file(&self) -> &std::fs::File {
        self.file
            .as_ref()
            .expect("staging file handle stays open until drop")
    }

    pub fn as_file_mut(&mut self) -> &mut std::fs::File {
        self.file
            .as_mut()
            .expect("staging file handle stays open until drop")
    }

    /// Reopens the staging file relative to its pinned directory handle and
    /// verifies that the underlying file identity `(volume, index)` matches.
    pub fn reopen(&self) -> io::Result<std::fs::File> {
        self.reopen_with_mode(true)
    }

    /// Reopens the staging file read-only relative to its pinned directory
    /// handle and verifies that `(volume, index)` still matches the file we
    /// created, so staged uploads never reopen by untrusted path traversal.
    pub fn reopen_read_only(&self) -> io::Result<std::fs::File> {
        self.reopen_with_mode(false)
    }

    fn reopen_with_mode(&self, writable: bool) -> io::Result<std::fs::File> {
        #[cfg(any(target_os = "linux", target_os = "macos"))]
        let opened = {
            use rustix::fs::{fstat, openat, FileType, Mode, OFlags};
            let access = if writable {
                OFlags::RDWR
            } else {
                OFlags::RDONLY
            };
            let fd = openat(
                &self.dir,
                &self.name,
                access | OFlags::NOFOLLOW | OFlags::CLOEXEC,
                Mode::empty(),
            )
            .map_err(io::Error::from)?;
            let file = std::fs::File::from(fd);
            let stat = fstat(&file)?;
            if FileType::from_raw_mode(stat.st_mode) != FileType::RegularFile {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidData,
                    "Staging file was replaced with a non-regular file",
                ));
            }
            file
        };
        #[cfg(not(any(target_os = "linux", target_os = "macos")))]
        let opened = {
            let meta = self.dir.symlink_metadata(&self.name)?;
            if !meta.is_file() {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidData,
                    "Staging file was replaced with a non-regular file",
                ));
            }
            let mut opts = cap_std::fs::OpenOptions::new();
            opts.read(true);
            if writable {
                opts.write(true);
            }
            self.dir.open_with(&self.name, &opts)?.into_std()
        };

        let id = FileIdentity::of_file(&opened)?;
        if id.volume != self.volume || id.index != self.index {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "Staging file was replaced while in use",
            ));
        }
        Ok(opened)
    }

    fn available_space(&self) -> io::Result<u64> {
        #[cfg(any(target_os = "linux", target_os = "macos"))]
        {
            let stat = rustix::fs::fstatvfs(self.as_file()).map_err(io::Error::from)?;
            #[allow(clippy::unnecessary_cast)]
            let block_size = (stat.f_frsize as u64).max(stat.f_bsize as u64);
            #[allow(clippy::unnecessary_cast)]
            Ok((stat.f_bavail as u64).saturating_mul(block_size))
        }
        #[cfg(not(any(target_os = "linux", target_os = "macos")))]
        {
            let dir = self
                .path
                .parent()
                .ok_or_else(|| io::Error::other("Staging file has no parent directory"))?;
            crate::fsutil::available_disk_space(dir)
        }
    }
}

impl Drop for StagingFile {
    fn drop(&mut self) {
        // Always close the open handle first (required on Windows before unlink).
        drop(self.file.take());
        #[cfg(any(target_os = "linux", target_os = "macos"))]
        {
            let _ = rustix::fs::unlinkat(&self.dir, &self.name, rustix::fs::AtFlags::empty());
        }
        #[cfg(not(any(target_os = "linux", target_os = "macos")))]
        {
            let _ = self.dir.remove_file(&self.name);
        }
    }
}

fn create_in_verified_dir(dir_path: &Path) -> Result<StagingFile> {
    let dir = open_verified_dir(dir_path)?;
    let name = format!(".supas3-stage-{}.tmp", uuid::Uuid::new_v4());
    let path = dir_path.join(&name);

    #[cfg(any(target_os = "linux", target_os = "macos"))]
    let file = {
        use rustix::fs::{openat, Mode, OFlags};
        let fd = openat(
            &dir,
            &name,
            OFlags::RDWR | OFlags::CREATE | OFlags::EXCL | OFlags::NOFOLLOW | OFlags::CLOEXEC,
            Mode::RUSR | Mode::WUSR,
        )
        .map_err(|errno| {
            AppError::IoError(format!(
                "Cannot create temporary file in staging directory '{}': {}",
                dir_path.display(),
                io::Error::from(errno)
            ))
        })?;
        std::fs::File::from(fd)
    };

    #[cfg(not(any(target_os = "linux", target_os = "macos")))]
    let file = dir
        .open_with(
            &name,
            cap_std::fs::OpenOptions::new()
                .read(true)
                .write(true)
                .create_new(true),
        )
        .map_err(|error| {
            AppError::IoError(format!(
                "Cannot create temporary file in staging directory '{}': {error}",
                dir_path.display()
            ))
        })?
        .into_std();

    let identity = match FileIdentity::of_file(&file) {
        Ok(id) => id,
        Err(error) => {
            drop(file);
            #[cfg(any(target_os = "linux", target_os = "macos"))]
            let _ = rustix::fs::unlinkat(&dir, &name, rustix::fs::AtFlags::empty());
            #[cfg(not(any(target_os = "linux", target_os = "macos")))]
            let _ = dir.remove_file(&name);
            return Err(AppError::IoError(format!(
                "Cannot inspect temporary file in staging directory '{}': {error}",
                dir_path.display()
            )));
        }
    };

    Ok(StagingFile {
        file: Some(file),
        dir,
        name,
        path,
        volume: identity.volume,
        index: identity.index,
    })
}

/// Validates a user-configured staging directory: must be an existing,
/// absolute, non-symlink directory (with no symlink ancestors) that is writable
/// by this process. Returns the normalized direct path.
pub fn validate_staging_dir(path: &Path) -> Result<PathBuf> {
    let normalized = check_basic_path(path)?;
    // Open via no-follow traversal and probe actual writability relative to the handle.
    let probe = create_in_verified_dir(&normalized).map_err(|err| match err {
        AppError::ConfigError(msg) => AppError::ConfigError(msg),
        AppError::IoError(msg) => AppError::IoError(format!(
            "Staging directory '{}' is not writable or accessible: {msg}",
            path.display()
        )),
        other => other,
    })?;
    drop(probe);
    Ok(normalized)
}

/// Returns the effective staging directory (custom or system temp dir) along
/// with its best-effort available free bytes.
pub fn dir_info(custom_dir: Option<&Path>) -> (PathBuf, Option<u64>) {
    let dir = custom_dir
        .filter(|p| !p.as_os_str().is_empty())
        .map(Path::to_path_buf)
        .unwrap_or_else(default_staging_dir);
    let available = crate::fsutil::available_disk_space(&dir).ok();
    (dir, available)
}

/// Creates a private temporary file in `staging_dir` (or the system temp dir
/// when `None`), optionally pre-checking that enough free disk space exists for
/// `needed` bytes plus safety headroom.
pub fn create_staging_file(staging_dir: Option<&Path>, needed: Option<u64>) -> Result<StagingFile> {
    let dir_path = match staging_dir {
        Some(dir) => check_basic_path(dir)?,
        None => {
            let default = default_staging_dir();
            std::fs::canonicalize(&default).unwrap_or_else(|_| normalize_system_prefix(&default))
        }
    };
    let temp = create_in_verified_dir(&dir_path)?;
    if let Some(bytes) = needed {
        check_staging_space(&temp, bytes)?;
    }
    Ok(temp)
}

/// Verifies that the filesystem holding `temp_file` has at least `needed` bytes
/// plus [`TEMP_DISK_MARGIN_BYTES`] of free headroom.
pub(crate) fn check_staging_space(temp_file: &StagingFile, needed: u64) -> Result<()> {
    let required = needed
        .checked_add(TEMP_DISK_MARGIN_BYTES)
        .ok_or_else(|| AppError::IoError("Staging size calculation overflowed.".into()))?;
    if let Ok(available) = temp_file.available_space() {
        if available < required {
            let dir_display = temp_file
                .path()
                .parent()
                .map(|p| p.display().to_string())
                .unwrap_or_else(|| temp_file.path().display().to_string());
            return Err(AppError::IoError(format!(
                "Not enough temporary disk space to stage this object ({} available in {}, {} required).",
                crate::s3::format_size(available),
                dir_display,
                crate::s3::format_size(required),
            )));
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn validates_regular_directory_and_creates_file_inside_it() {
        let dir = tempfile::tempdir().unwrap();
        let validated = validate_staging_dir(dir.path()).unwrap();
        assert_eq!(validated, normalize_system_prefix(dir.path()));

        let file = create_staging_file(Some(&validated), Some(1024)).unwrap();
        assert_eq!(file.path().parent(), Some(validated.as_path()));
        let reopened = file.reopen().unwrap();
        assert_eq!(
            FileIdentity::of_file(&reopened).unwrap().index,
            FileIdentity::of_file(file.as_file()).unwrap().index
        );
        let staged_path = file.path().to_path_buf();
        drop(file);
        assert!(
            !staged_path.exists(),
            "staging file must be unlinked on drop"
        );

        let (effective, free) = dir_info(Some(&validated));
        assert_eq!(effective, validated);
        assert!(free.unwrap_or(0) > 0);
    }

    #[test]
    fn rejects_relative_missing_file_and_oversized_staging_requests() {
        assert!(validate_staging_dir(Path::new("")).is_err());
        assert!(validate_staging_dir(Path::new("relative/tmp")).is_err());
        let dir = tempfile::tempdir().unwrap();
        assert!(validate_staging_dir(&dir.path().join("missing")).is_err());
        let regular_file = dir.path().join("not-a-dir.txt");
        std::fs::write(&regular_file, b"hi").unwrap();
        assert!(validate_staging_dir(&regular_file).is_err());

        // Requesting near-u64::MAX must be refused by space preflight.
        assert!(create_staging_file(Some(dir.path()), Some(u64::MAX - 1024)).is_err());
    }

    #[cfg(unix)]
    #[test]
    fn rejects_final_and_ancestor_symlink_staging_directories() {
        let root = tempfile::tempdir().unwrap();
        let real = root.path().join("real");
        let nested = real.join("nested");
        let link = root.path().join("link");
        std::fs::create_dir_all(&nested).unwrap();
        std::os::unix::fs::symlink(&real, &link).unwrap();

        // Final-component symlink must be rejected.
        assert!(validate_staging_dir(&link).is_err());
        assert!(create_staging_file(Some(&link), None).is_err());

        // Ancestor symlink must also be rejected.
        let through_ancestor = link.join("nested");
        assert!(validate_staging_dir(&through_ancestor).is_err());
        assert!(create_staging_file(Some(&through_ancestor), None).is_err());
    }
}
