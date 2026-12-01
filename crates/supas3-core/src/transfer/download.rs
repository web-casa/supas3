use cap_std::fs::{Dir, OpenOptions};
use std::ffi::OsString;
use std::io;
use std::path::{Component, Path, PathBuf};
use std::sync::Arc;
use tokio::io::AsyncWriteExt;

#[derive(Debug)]
pub struct DownloadDestination {
    root: Arc<Dir>,
    relative_path: PathBuf,
    overwrite: bool,
    /// When true, every intermediate subdirectory under `root` is walked and
    /// created component-by-component with `O_NOFOLLOW` / Windows reparse-point
    /// rejection so symlinks inside a sync root can never redirect writes.
    strict_nofollow: bool,
    /// When replacing: the file being replaced, by its full path, and the
    /// identity it had when the user chose to replace it. The replacement
    /// is refused if it has changed since.
    replace_only_if: Option<(PathBuf, crate::fsutil::FileIdentity)>,
}

impl DownloadDestination {
    pub fn open_root(path: &Path) -> io::Result<Arc<Dir>> {
        Dir::open_ambient_dir(path, cap_std::ambient_authority()).map(Arc::new)
    }

    pub fn new(root: Arc<Dir>, relative_path: PathBuf, overwrite: bool) -> io::Result<Self> {
        if relative_path.as_os_str().is_empty()
            || relative_path
                .components()
                .any(|part| !matches!(part, Component::Normal(_)))
        {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "Invalid download destination",
            ));
        }
        Ok(Self {
            root,
            relative_path,
            overwrite,
            strict_nofollow: false,
            replace_only_if: None,
        })
    }

    /// Creates a no-overwrite destination inside an already-verified root handle
    /// (from `open_verified_folder`) with strict per-component no-follow parent
    /// creation.
    pub fn new_verified_root(root: Arc<Dir>, relative_path: PathBuf) -> io::Result<Self> {
        let mut dest = Self::new(root, relative_path, false)?;
        dest.strict_nofollow = true;
        Ok(dest)
    }

    /// Creates a conditional-replacement destination inside an already-verified
    /// root handle with strict per-component no-follow parent creation and
    /// `NOFOLLOW` target identity verification at commit time.
    pub fn new_replacing_verified_root(
        root: Arc<Dir>,
        relative_path: PathBuf,
        display_path: PathBuf,
        identity: crate::fsutil::FileIdentity,
    ) -> io::Result<Self> {
        let mut dest = Self::new(root, relative_path, true)?;
        dest.strict_nofollow = true;
        dest.replace_only_if = Some((display_path, identity));
        Ok(dest)
    }

    /// Replaces the file at `path` only if it still has `identity`.
    pub fn replacing(path: &Path, identity: crate::fsutil::FileIdentity) -> io::Result<Self> {
        let mut destination = Self::from_path(path, true)?;
        destination.replace_only_if = Some((path.to_path_buf(), identity));
        Ok(destination)
    }

    pub fn from_path(path: &Path, overwrite: bool) -> io::Result<Self> {
        let parent = path
            .parent()
            .filter(|parent| !parent.as_os_str().is_empty())
            .ok_or_else(|| {
                io::Error::new(io::ErrorKind::InvalidInput, "Choose a download directory")
            })?;
        let name = path.file_name().ok_or_else(|| {
            io::Error::new(io::ErrorKind::InvalidInput, "Choose a download filename")
        })?;
        Self::new(Self::open_root(parent)?, PathBuf::from(name), overwrite)
    }

    /// The folder the download goes into, created if missing, and the name
    /// it gets there; refused when that name is taken and not to be replaced.
    fn parent_and_name(&self) -> io::Result<(Dir, OsString)> {
        let parent = self.parent()?;
        let final_name = self
            .relative_path
            .file_name()
            .ok_or_else(|| {
                io::Error::new(io::ErrorKind::InvalidInput, "Choose a download filename")
            })?
            .to_os_string();
        if !self.overwrite && parent.symlink_metadata(&final_name).is_ok() {
            return Err(io::Error::new(
                io::ErrorKind::AlreadyExists,
                "The download destination already exists",
            ));
        }
        Ok((parent, final_name))
    }

    fn parent(&self) -> io::Result<Dir> {
        let relative_parent = self.relative_path.parent().unwrap_or(Path::new(""));
        if relative_parent.as_os_str().is_empty() {
            self.root.try_clone()
        } else if self.strict_nofollow {
            crate::fsutil::open_or_create_subdir_nofollow(&self.root, relative_parent)
        } else {
            self.root.create_dir_all(relative_parent)?;
            self.root.open_dir(relative_parent)
        }
    }

    /// supaS3: removes a temporary file kept for a later attempt, if it is
    /// still the one that was kept.
    pub fn discard(&self, temporary_name: &str, identity: crate::fsutil::FileIdentity) {
        if let Ok(parent) = self.parent() {
            let _ = remove_kept(&parent, temporary_name, identity);
        }
    }

    /// Removes a stale chunked `.part` temporary file if it is still a regular
    /// file matching the original `(volume, index)` (used when a periodic
    /// checkpoint or corrupted `.part` is rejected on reopen so large sparse
    /// files are never leaked, without ever removing an unrelated replacement).
    pub fn discard_stale_inode(&self, temporary_name: &str, identity: crate::fsutil::FileIdentity) {
        if let Ok(parent) = self.parent() {
            let _ = remove_kept_matching_inode(&parent, temporary_name, identity);
        }
    }

    pub fn begin(&self) -> io::Result<PendingDownload> {
        let (parent, final_name) = self.parent_and_name()?;
        let temporary_name = format!(".supas3-{}.part", uuid::Uuid::new_v4());
        let file = parent.open_with(
            &temporary_name,
            OpenOptions::new().write(true).create_new(true),
        )?;
        Ok(PendingDownload {
            file: Some(tokio::fs::File::from_std(file.into_std())),
            parent,
            temporary_name,
            final_name,
            overwrite: self.overwrite,
            replace_only_if: self.replace_only_if.clone(),
            kept: false,
        })
    }

    /// Creates a new preallocated temporary file of exact size `total` for a
    /// multi-range concurrent download. Ownership of the sole `std::fs::File`
    /// handle is returned separately so a dedicated writer actor can hold and
    /// close it deterministically before [`DownloadCommitter::commit`] or drop.
    pub fn begin_chunked(&self, total: u64) -> io::Result<(std::fs::File, DownloadCommitter)> {
        let (parent, final_name) = self.parent_and_name()?;
        let temporary_name = format!(".supas3-{}.part", uuid::Uuid::new_v4());
        let std_file = parent
            .open_with(
                &temporary_name,
                OpenOptions::new().read(true).write(true).create_new(true),
            )?
            .into_std();
        let committer = DownloadCommitter {
            parent,
            temporary_name,
            final_name,
            overwrite: self.overwrite,
            replace_only_if: self.replace_only_if.clone(),
            kept: false,
        };
        if let Err(error) = std_file.set_len(total).and_then(|()| std_file.sync_data()) {
            // Close the file handle before `committer` drops and unlinks the file.
            drop(std_file);
            drop(committer);
            return Err(error);
        }
        Ok((std_file, committer))
    }

    /// Reopens a kept preallocated temporary file for a chunked multi-range
    /// download without truncating it. Verifies regular-file type (`O_NOFOLLOW`
    /// + `fstat` on Unix) and `size == total`.
    ///
    /// When `clean_shutdown` is true, requires an exact [`FileIdentity`] match
    /// (including `mtime`/`ctime`). When `clean_shutdown` is false (crash
    /// recovery from a periodic barrier checkpoint), requires stable file
    /// identity `(volume, index, size)` with non-decreasing timestamps and
    /// opens read-write so the caller can verify every completed chunk's
    /// SHA-256 digest before reusing it.
    pub fn reopen_chunked(
        &self,
        temporary_name: &str,
        total: u64,
        expected_identity: crate::fsutil::FileIdentity,
        clean_shutdown: bool,
    ) -> io::Result<(std::fs::File, DownloadCommitter)> {
        if expected_identity.size != total {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "The kept chunked download size does not match the object",
            ));
        }
        let (parent, final_name) = self.parent_and_name()?;
        let std_file = if clean_shutdown {
            open_kept_std_file(&parent, temporary_name, expected_identity, false)?
        } else {
            open_kept_chunked_crash_file(&parent, temporary_name, total, expected_identity)?
        };
        Ok((
            std_file,
            DownloadCommitter {
                parent,
                temporary_name: temporary_name.to_string(),
                final_name,
                overwrite: self.overwrite,
                replace_only_if: self.replace_only_if.clone(),
                kept: false,
            },
        ))
    }

    /// supaS3: opens the temporary file an earlier attempt kept, cut back to
    /// `bytes`, to write the rest after it. Refused unless it is still a
    /// plain file with the identity it was kept with.
    ///
    /// On Unix, opens with `O_NOFOLLOW` and checks `fstat` directly on the
    /// opened descriptor to eliminate the symlink/path TOCTOU window between
    /// inspection and open. (Note: once `finish_writing` closes the handle,
    /// same-directory adversarial modification before `commit` remains outside
    /// standard POSIX atomic rename guarantees without `linkat(AT_EMPTY_PATH)`.)
    pub async fn resume(
        &self,
        temporary_name: &str,
        bytes: u64,
        identity: crate::fsutil::FileIdentity,
    ) -> io::Result<PendingDownload> {
        let mut pending = self.begin_named(temporary_name, identity)?;
        let file = pending
            .file
            .as_mut()
            .ok_or_else(|| io::Error::other("Download is closed"))?;
        file.set_len(bytes).await?;
        tokio::io::AsyncSeekExt::seek(file, io::SeekFrom::Start(bytes)).await?;
        Ok(pending)
    }

    fn begin_named(
        &self,
        temporary_name: &str,
        expected_identity: crate::fsutil::FileIdentity,
    ) -> io::Result<PendingDownload> {
        let (parent, final_name) = self.parent_and_name()?;
        let std_file = open_kept_std_file(&parent, temporary_name, expected_identity, false)?;
        Ok(PendingDownload {
            file: Some(tokio::fs::File::from_std(std_file)),
            final_name,
            parent,
            temporary_name: temporary_name.to_string(),
            overwrite: self.overwrite,
            replace_only_if: self.replace_only_if.clone(),
            kept: false,
        })
    }
}

/// Returns true when `name` matches supaS3's `.supas3-<uuid>.part` temporary
/// download filename pattern.
pub fn is_temp_name(name: &str) -> bool {
    validate_temp_name(name).is_ok()
}

fn validate_temp_name(temporary_name: &str) -> io::Result<()> {
    if !(temporary_name.starts_with(".supas3-") && temporary_name.ends_with(".part"))
        || temporary_name.contains(['/', '\\'])
    {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "Not a download's temporary file",
        ));
    }
    Ok(())
}

fn open_regular_kept_file(
    parent: &Dir,
    temporary_name: &str,
    read_write: bool,
) -> io::Result<std::fs::File> {
    validate_temp_name(temporary_name)?;
    #[cfg(unix)]
    {
        use rustix::fs::{fstat, openat, FileType, Mode, OFlags};
        let access = if read_write {
            OFlags::RDWR
        } else {
            OFlags::WRONLY
        };
        let fd = openat(
            parent,
            temporary_name,
            access | OFlags::NOFOLLOW | OFlags::CLOEXEC,
            Mode::empty(),
        )
        .map_err(|errno| {
            if errno == rustix::io::Errno::LOOP {
                io::Error::other("The kept part of the download is not a regular file")
            } else {
                io::Error::from(errno)
            }
        })?;
        let std_file = std::fs::File::from(fd);
        let stat = fstat(&std_file)?;
        if FileType::from_raw_mode(stat.st_mode) != FileType::RegularFile {
            return Err(io::Error::other(
                "The kept part of the download is not a file",
            ));
        }
        Ok(std_file)
    }
    #[cfg(not(unix))]
    {
        crate::fsutil::open_regular_file_in_dir_nofollow(
            parent,
            std::ffi::OsStr::new(temporary_name),
            true,
            read_write,
        )
    }
}

fn open_kept_std_file(
    parent: &Dir,
    temporary_name: &str,
    expected_identity: crate::fsutil::FileIdentity,
    read_write: bool,
) -> io::Result<std::fs::File> {
    #[cfg(windows)]
    {
        validate_temp_name(temporary_name)?;
        // On Windows 11 NTFS, opening a file with `GENERIC_WRITE` causes the
        // `WdFilter.sys` minifilter to purge its `$KERNEL.PURGE.ESBCACHE` scan
        // attribute during `IRP_MJ_CREATE`, advancing `ChangeTime` before the
        // handle returns. Verify exact `FileIdentity` (including `ChangeTime`)
        // on a non-following read-only handle first, then open the writable
        // handle while keeping `ro_file` open so `(volume, index)` cannot be
        // recycled in between.
        let ro_file = crate::fsutil::open_regular_file_in_dir_nofollow(
            parent,
            std::ffi::OsStr::new(temporary_name),
            false,
            true,
        )?;
        if crate::fsutil::FileIdentity::of_file(&ro_file)? != expected_identity {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "The kept part of the download changed since",
            ));
        }
        let std_file = open_regular_kept_file(parent, temporary_name, read_write)?;
        let actual = crate::fsutil::FileIdentity::of_file(&std_file)?;
        drop(ro_file);
        let same_content = actual.volume == expected_identity.volume
            && actual.index == expected_identity.index
            && actual.size == expected_identity.size
            && actual.modified_nanos == expected_identity.modified_nanos
            && actual.changed_nanos >= expected_identity.changed_nanos;
        if !same_content {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "The kept part of the download changed since",
            ));
        }
        Ok(std_file)
    }
    #[cfg(not(windows))]
    {
        let std_file = open_regular_kept_file(parent, temporary_name, read_write)?;
        if crate::fsutil::FileIdentity::of_file(&std_file)? != expected_identity {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "The kept part of the download changed since",
            ));
        }
        Ok(std_file)
    }
}

fn open_kept_chunked_crash_file(
    parent: &Dir,
    temporary_name: &str,
    total: u64,
    expected_identity: crate::fsutil::FileIdentity,
) -> io::Result<std::fs::File> {
    let std_file = open_regular_kept_file(parent, temporary_name, true)?;
    let actual = crate::fsutil::FileIdentity::of_file(&std_file)?;
    let same_file = actual.size == total
        && actual.volume == expected_identity.volume
        && actual.index == expected_identity.index
        && actual.modified_nanos >= expected_identity.modified_nanos
        && actual.changed_nanos >= expected_identity.changed_nanos;
    if !same_file {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "The kept chunked download file identity is no longer valid",
        ));
    }
    Ok(std_file)
}

/// Verifies that every chunk listed in `completed` on `file` matches its
/// recorded SHA-256 digest in `chunk_hashes`. Returns `InvalidData` if any
/// byte differs or any hash is missing.
pub fn verify_completed_chunk_hashes(
    file: &mut std::fs::File,
    total: u64,
    chunk_size: u64,
    completed: &[u32],
    chunk_hashes: &std::collections::BTreeMap<u32, String>,
) -> io::Result<()> {
    use sha2::Digest as _;
    use std::io::{Read as _, Seek as _, SeekFrom};

    let mut buffer = vec![0u8; 256 * 1024];
    for &index in completed {
        let Some(expected_hex) = chunk_hashes.get(&index) else {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                format!("Missing checksum for completed chunk {index}"),
            ));
        };
        let Some((offset, length)) =
            crate::transfer::resume::chunk_bounds(index, total, chunk_size)
        else {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                format!("Invalid chunk index {index} in checkpoint"),
            ));
        };
        file.seek(SeekFrom::Start(offset))?;
        let mut hasher = sha2::Sha256::new();
        let mut remaining = length;
        while remaining > 0 {
            let to_read = (remaining as usize).min(buffer.len());
            file.read_exact(&mut buffer[..to_read])?;
            hasher.update(&buffer[..to_read]);
            remaining -= to_read as u64;
        }
        let actual_hex: String = hasher
            .finalize()
            .iter()
            .map(|b| format!("{b:02x}"))
            .collect();
        if !actual_hex.eq_ignore_ascii_case(expected_hex) {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                format!("Completed chunk {index} failed integrity verification"),
            ));
        }
    }
    Ok(())
}

/// Manages final atomic commit or cleanup of a chunked download's `.part` file
/// after the writer actor has flushed and closed the underlying file handle.
pub struct DownloadCommitter {
    parent: Dir,
    temporary_name: String,
    final_name: OsString,
    overwrite: bool,
    replace_only_if: Option<(PathBuf, crate::fsutil::FileIdentity)>,
    kept: bool,
}

impl DownloadCommitter {
    pub fn temporary_name(&self) -> &str {
        &self.temporary_name
    }

    pub fn try_clone_parent(&self) -> io::Result<Dir> {
        self.parent.try_clone()
    }

    /// Re-reads the non-following [`crate::fsutil::FileIdentity`] of a `.part`
    /// file immediately after its writable handle is closed (so Windows NTFS
    /// has flushed `IRP_MJ_CLEANUP` metadata updates such as `ChangeTime`),
    /// verifying that `(volume, index)` still matches the handle that wrote it.
    pub fn verify_closed_identity(
        parent: &Dir,
        temporary_name: &str,
        expected_volume: u64,
        expected_index: u64,
    ) -> io::Result<crate::fsutil::FileIdentity> {
        validate_temp_name(temporary_name)?;
        let identity =
            crate::fsutil::FileIdentity::in_dir_nofollow(parent, temporary_name.as_ref())?;
        if identity.volume != expected_volume || identity.index != expected_index {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "The kept part of the download was replaced while closing",
            ));
        }
        Ok(identity)
    }

    pub fn mark_kept(&mut self) {
        self.kept = true;
    }

    pub fn commit(self) -> io::Result<()> {
        commit_temp_file(
            &self.parent,
            &self.temporary_name,
            &self.final_name,
            self.overwrite,
            &self.replace_only_if,
        )
    }
}

impl Drop for DownloadCommitter {
    fn drop(&mut self) {
        if self.kept {
            return;
        }
        if let Err(error) = self.parent.remove_file(&self.temporary_name) {
            if error.kind() != io::ErrorKind::NotFound {
                log::warn!("Could not remove download temporary file: {error}");
            }
        }
    }
}

/// supaS3: removes `temporary_name` from `folder` if it is a download's
/// temporary file, a plain file, and still has `identity`.
pub fn remove_kept(
    folder: &Dir,
    temporary_name: &str,
    identity: crate::fsutil::FileIdentity,
) -> io::Result<()> {
    validate_temp_name(temporary_name)?;
    if !folder.symlink_metadata(temporary_name)?.is_file()
        || crate::fsutil::FileIdentity::in_dir(folder, temporary_name.as_ref())? != identity
    {
        return Err(io::Error::other(
            "The kept part of the download changed since",
        ));
    }
    folder.remove_file(temporary_name)
}

/// Removes `temporary_name` from `folder` if it is a `.supas3-*.part` regular
/// file with the same underlying `(volume, index)` as `identity` (allowing
/// `mtime`/`ctime`/`size` to have changed due to interrupted in-flight writes,
/// while refusing symlinks or unrelated replacement files).
pub fn remove_kept_matching_inode(
    folder: &Dir,
    temporary_name: &str,
    identity: crate::fsutil::FileIdentity,
) -> io::Result<()> {
    validate_temp_name(temporary_name)?;
    if !folder.symlink_metadata(temporary_name)?.is_file() {
        return Err(io::Error::other(
            "The kept part of the download is not a regular file",
        ));
    }
    let actual = crate::fsutil::FileIdentity::in_dir(folder, temporary_name.as_ref())?;
    if actual.volume != identity.volume || actual.index != identity.index {
        return Err(io::Error::other(
            "The kept part of the download was replaced by a different file",
        ));
    }
    folder.remove_file(temporary_name)
}

pub struct PendingDownload {
    file: Option<tokio::fs::File>,
    parent: Dir,
    temporary_name: String,
    final_name: OsString,
    overwrite: bool,
    replace_only_if: Option<(PathBuf, crate::fsutil::FileIdentity)>,
    /// supaS3: kept for a later attempt, so not removed when dropped.
    kept: bool,
}

impl PendingDownload {
    /// supaS3: keeps the temporary file for a later attempt: writes out what
    /// is buffered and says what was kept, as its name, length and identity.
    pub async fn keep(mut self) -> io::Result<(String, u64, crate::fsutil::FileIdentity)> {
        let file = self
            .file
            .as_mut()
            .ok_or_else(|| io::Error::other("Download is closed"))?;
        file.flush().await?;
        file.sync_data().await?;
        self.file.take();
        let identity =
            crate::fsutil::FileIdentity::in_dir(&self.parent, self.temporary_name.as_ref())?;
        self.kept = true;
        Ok((self.temporary_name.clone(), identity.size, identity))
    }

    /// How much of the download the temporary file holds.
    pub async fn written(&mut self) -> io::Result<u64> {
        let file = self
            .file
            .as_mut()
            .ok_or_else(|| io::Error::other("Download is closed"))?;
        file.flush().await?;
        Ok(file.metadata().await?.len())
    }

    pub async fn write_all(&mut self, bytes: &[u8]) -> io::Result<()> {
        let file = self
            .file
            .as_mut()
            .ok_or_else(|| io::Error::other("Download is closed"))?;
        file.write_all(bytes).await
    }

    pub async fn finish_writing(&mut self) -> io::Result<()> {
        let file = self
            .file
            .as_mut()
            .ok_or_else(|| io::Error::other("Download is closed"))?;
        file.flush().await?;
        file.sync_all().await?;
        self.file.take();
        Ok(())
    }

    pub fn commit(self) -> io::Result<()> {
        if self.file.is_some() {
            return Err(io::Error::other("Download has not finished writing"));
        }
        commit_temp_file(
            &self.parent,
            &self.temporary_name,
            &self.final_name,
            self.overwrite,
            &self.replace_only_if,
        )
    }
}

fn commit_temp_file(
    parent: &Dir,
    temporary_name: &str,
    final_name: &std::ffi::OsStr,
    overwrite: bool,
    replace_only_if: &Option<(PathBuf, crate::fsutil::FileIdentity)>,
) -> io::Result<()> {
    if overwrite {
        if let Some((path, identity)) = replace_only_if {
            // Inspect without following symlinks so a symlink planted at the
            // destination can never masquerade as the previously verified file.
            let meta = parent.symlink_metadata(final_name)?;
            if !meta.is_file() || meta.is_symlink() {
                return Err(io::Error::other(format!(
                    "{} is no longer a regular file; it was kept as it is.",
                    path.display()
                )));
            }
            if crate::fsutil::FileIdentity::in_dir_nofollow(parent, final_name)? != *identity {
                return Err(io::Error::other(format!(
                    "{} changed after it was chosen to be replaced; it was kept as it is.",
                    path.display()
                )));
            }
        }
        parent.rename(temporary_name, parent, final_name)?;
    } else {
        #[cfg(any(target_os = "linux", target_os = "macos"))]
        match rustix::fs::renameat_with(
            parent,
            temporary_name,
            parent,
            final_name,
            rustix::fs::RenameFlags::NOREPLACE,
        ) {
            Ok(()) => {}
            Err(
                rustix::io::Errno::INVAL | rustix::io::Errno::NOSYS | rustix::io::Errno::OPNOTSUPP,
            ) => {
                // Strict atomic fallback for FUSE/SMB/older NFS mounts that
                // lack RENAME_NOREPLACE: hard_link atomically fails with
                // AlreadyExists if the destination exists, and Drop removes
                // `temporary_name` (logging if unlink fails, without
                // failing the already-committed destination).
                match parent.hard_link(temporary_name, parent, final_name) {
                    Ok(()) => {}
                    Err(error) if error.kind() == io::ErrorKind::AlreadyExists => {
                        return Err(error);
                    }
                    Err(error) => {
                        return Err(io::Error::new(
                            io::ErrorKind::Unsupported,
                            format!(
                                "This filesystem does not support atomic no-overwrite downloads ({error})"
                            ),
                        ));
                    }
                }
            }
            Err(errno) => return Err(io::Error::from(errno)),
        }
        #[cfg(windows)]
        {
            let handle = parent.try_clone()?.into_std_file();
            let path = winx::file::get_file_path(&handle)?;
            crate::fsutil::rename_no_clobber(&path.join(temporary_name), &path.join(final_name))?;
        }
        #[cfg(not(any(target_os = "linux", target_os = "macos", windows)))]
        parent.hard_link(temporary_name, parent, final_name)?;
    }
    Ok(())
}

impl Drop for PendingDownload {
    fn drop(&mut self) {
        self.file.take();
        if self.kept {
            return;
        }
        if let Err(error) = self.parent.remove_file(&self.temporary_name) {
            if error.kind() != io::ErrorKind::NotFound {
                log::warn!("Could not remove download temporary file: {error}");
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    struct Fixture(PathBuf);
    impl Fixture {
        fn new() -> Self {
            let path =
                std::env::temp_dir().join(format!("supas3-download-test-{}", uuid::Uuid::new_v4()));
            std::fs::create_dir_all(&path).unwrap();
            Self(path)
        }
        fn destination(&self, overwrite: bool) -> DownloadDestination {
            DownloadDestination::from_path(&self.0.join("result.txt"), overwrite).unwrap()
        }
    }
    impl Drop for Fixture {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    #[tokio::test]
    async fn interrupted_download_preserves_existing_file_and_removes_temporary_file() {
        let fixture = Fixture::new();
        let final_path = fixture.0.join("result.txt");
        std::fs::write(&final_path, b"original").unwrap();
        let mut pending = fixture.destination(true).begin().unwrap();
        pending.write_all(b"partial").await.unwrap();
        drop(pending);
        assert_eq!(std::fs::read(final_path).unwrap(), b"original");
        assert_eq!(std::fs::read_dir(&fixture.0).unwrap().count(), 1);
    }

    #[tokio::test]
    async fn complete_download_only_replaces_an_existing_file_when_requested() {
        let fixture = Fixture::new();
        let final_path = fixture.0.join("result.txt");
        let mut first = fixture.destination(false).begin().unwrap();
        first.write_all(b"first").await.unwrap();
        assert!(!final_path.exists());
        first.finish_writing().await.unwrap();
        first.commit().unwrap();
        assert!(fixture.destination(false).begin().is_err());
        let mut replacement = fixture.destination(true).begin().unwrap();
        replacement.write_all(b"replacement").await.unwrap();
        assert_eq!(std::fs::read(&final_path).unwrap(), b"first");
        replacement.finish_writing().await.unwrap();
        replacement.commit().unwrap();
        assert_eq!(std::fs::read(final_path).unwrap(), b"replacement");
    }

    #[tokio::test]
    async fn competing_downloads_cannot_overwrite_each_other() {
        let fixture = Fixture::new();
        let mut first = fixture.destination(false).begin().unwrap();
        let mut second = fixture.destination(false).begin().unwrap();
        first.write_all(b"first").await.unwrap();
        second.write_all(b"second").await.unwrap();
        first.finish_writing().await.unwrap();
        second.finish_writing().await.unwrap();
        first.commit().unwrap();
        assert_eq!(
            second.commit().unwrap_err().kind(),
            io::ErrorKind::AlreadyExists
        );
        assert_eq!(
            std::fs::read(fixture.0.join("result.txt")).unwrap(),
            b"first"
        );
        assert_eq!(std::fs::read_dir(&fixture.0).unwrap().count(), 1);
    }

    #[tokio::test]
    async fn aborting_a_task_does_not_leave_a_partial_destination() {
        let fixture = Fixture::new();
        let destination = fixture.destination(false);
        let (ready, started) = tokio::sync::oneshot::channel();
        let task = tokio::spawn(async move {
            let mut download = destination.begin().unwrap();
            download.write_all(b"partial").await.unwrap();
            ready.send(()).unwrap();
            std::future::pending::<()>().await;
        });
        started.await.unwrap();
        task.abort();
        assert!(task.await.unwrap_err().is_cancelled());
        assert_eq!(std::fs::read_dir(&fixture.0).unwrap().count(), 0);
    }

    #[tokio::test]
    async fn nested_folder_download_creates_directories_inside_the_root() {
        let fixture = Fixture::new();
        let root = DownloadDestination::open_root(&fixture.0).unwrap();
        let destination =
            DownloadDestination::new(root, PathBuf::from("reports/2026/result.txt"), false)
                .unwrap();
        let mut download = destination.begin().unwrap();
        download.write_all(b"complete").await.unwrap();
        download.finish_writing().await.unwrap();
        download.commit().unwrap();
        assert_eq!(
            std::fs::read(fixture.0.join("reports/2026/result.txt")).unwrap(),
            b"complete"
        );
    }

    #[cfg(unix)]
    #[test]
    fn symlinks_cannot_redirect_a_folder_download_outside_its_root() {
        let selected = Fixture::new();
        let outside = Fixture::new();
        let root = DownloadDestination::open_root(&selected.0).unwrap();
        let destination =
            DownloadDestination::new(root, PathBuf::from("reports/result.txt"), false).unwrap();
        std::os::unix::fs::symlink(&outside.0, selected.0.join("reports")).unwrap();
        assert!(destination.begin().is_err());
        assert!(!outside.0.join("result.txt").exists());
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn resume_refuses_symlink_in_place_of_kept_part_file() {
        let fixture = Fixture::new();
        let outside = Fixture::new();
        let target = outside.0.join("victim.txt");
        std::fs::write(&target, b"important").unwrap();
        let identity = crate::fsutil::FileIdentity::of(&target).unwrap();
        let part_name = ".supas3-symlink.part";
        std::os::unix::fs::symlink(&target, fixture.0.join(part_name)).unwrap();

        let err = fixture
            .destination(false)
            .resume(part_name, 0, identity)
            .await
            .err()
            .expect("resuming through a symlink must fail");
        assert!(err.to_string().contains("not a regular file"));
        assert_eq!(std::fs::read(&target).unwrap(), b"important");
    }

    #[test]
    fn chunked_download_preallocates_reopens_without_truncating_and_rejects_tampering() {
        use std::io::{Seek as _, SeekFrom, Write as _};
        let fixture = Fixture::new();
        let dest = fixture.destination(false);
        let (mut file, mut committer) = dest.begin_chunked(16).unwrap();
        let temp_name = committer.temporary_name().to_string();
        file.seek(SeekFrom::Start(8)).unwrap();
        file.write_all(b"ABCDEFGH").unwrap();
        file.sync_data().unwrap();
        let pre_close = crate::fsutil::FileIdentity::of_file(&file).unwrap();
        assert_eq!(pre_close.size, 16);
        let parent_clone = committer.try_clone_parent().unwrap();
        drop(file);
        let identity = DownloadCommitter::verify_closed_identity(
            &parent_clone,
            &temp_name,
            pre_close.volume,
            pre_close.index,
        )
        .unwrap();
        committer.mark_kept();
        drop(committer);

        // Reopen must preserve the second half without truncating and commit cleanly.
        let (mut reopened, committer2) =
            dest.reopen_chunked(&temp_name, 16, identity, true).unwrap();
        reopened.seek(SeekFrom::Start(0)).unwrap();
        reopened.write_all(b"01234567").unwrap();
        reopened.sync_all().unwrap();
        drop(reopened);
        committer2.commit().unwrap();
        assert_eq!(
            std::fs::read(fixture.0.join("result.txt")).unwrap(),
            b"01234567ABCDEFGH"
        );
        assert_eq!(std::fs::read_dir(&fixture.0).unwrap().count(), 1);
    }

    #[test]
    fn chunked_crash_checkpoint_recovers_after_subsequent_write_and_detects_tampering() {
        use sha2::Digest as _;
        use std::io::{Seek as _, SeekFrom, Write as _};

        let fixture = Fixture::new();
        let dest = fixture.destination(false);
        let (mut file, mut committer) = dest.begin_chunked(16).unwrap();
        let temp_name = committer.temporary_name().to_string();

        // Chunk 0 (bytes 0..8) completed at periodic barrier.
        file.seek(SeekFrom::Start(0)).unwrap();
        file.write_all(b"01234567").unwrap();
        file.sync_data().unwrap();
        let barrier_id = crate::fsutil::FileIdentity::of_file(&file).unwrap();
        let hash0: String = sha2::Sha256::digest(b"01234567")
            .iter()
            .map(|b| format!("{b:02x}"))
            .collect();
        let mut hashes = std::collections::BTreeMap::new();
        hashes.insert(0, hash0);

        // Simulate subsequent partial write into chunk 1 (bytes 8..12) before a crash,
        // which advances mtime/ctime beyond `barrier_id`.
        std::thread::sleep(std::time::Duration::from_millis(15));
        file.seek(SeekFrom::Start(8)).unwrap();
        file.write_all(b"PART").unwrap();
        file.sync_data().unwrap();
        committer.mark_kept();
        drop(file);
        drop(committer);

        // Clean reopen fails because mtime/ctime changed, while crash reopen + SHA-256 succeeds.
        let (mut recovered, mut committer2) = dest
            .reopen_chunked(&temp_name, 16, barrier_id, false)
            .unwrap();
        verify_completed_chunk_hashes(&mut recovered, 16, 8, &[0], &hashes).unwrap();

        // Tampering with completed chunk 0 must be caught immediately.
        recovered.seek(SeekFrom::Start(0)).unwrap();
        recovered.write_all(b"X1234567").unwrap();
        recovered.sync_data().unwrap();
        assert_eq!(
            verify_completed_chunk_hashes(&mut recovered, 16, 8, &[0], &hashes)
                .unwrap_err()
                .kind(),
            io::ErrorKind::InvalidData
        );
        committer2.mark_kept();
        drop(recovered);
        drop(committer2);

        // Safe inode-matched cleanup removes the rejected stale `.part` file.
        dest.discard_stale_inode(&temp_name, barrier_id);
        assert_eq!(std::fs::read_dir(&fixture.0).unwrap().count(), 0);
    }

    #[cfg(unix)]
    #[test]
    fn reopen_chunked_refuses_symlink_and_wrong_size_or_identity() {
        let fixture = Fixture::new();
        let outside = Fixture::new();
        let victim = outside.0.join("victim.bin");
        std::fs::write(&victim, b"0123456789abcdef").unwrap();
        let id = crate::fsutil::FileIdentity::of(&victim).unwrap();
        let part_name = ".supas3-chunked-link.part";
        std::os::unix::fs::symlink(&victim, fixture.0.join(part_name)).unwrap();

        let dest = fixture.destination(false);
        assert!(dest.reopen_chunked(part_name, 16, id, true).is_err());
        assert!(dest.reopen_chunked(part_name, 16, id, false).is_err());
        assert!(dest.reopen_chunked(part_name, 32, id, true).is_err());
        assert_eq!(std::fs::read(&victim).unwrap(), b"0123456789abcdef");
    }
}
