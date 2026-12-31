use crate::{
    Error, ErrorKind, Result, files,
    publish::persist_new_or,
    recovery_copy::{check_payload_size, stage},
};
use std::{
    fs, io,
    path::{Path, PathBuf},
};

const INVALID: ErrorKind = ErrorKind::InvalidDestination;

type DirectoryIdentity = (u64, u128);

/// A place outside the store to export a payload to.
///
/// It remembers the output and protected directories themselves, not just their paths, and stops
/// if either is swapped before the file is in place.
#[derive(Debug)]
pub struct RecoveryDestination {
    protected: PathBuf,
    protected_identity: Option<DirectoryIdentity>,
    path: PathBuf,
    parent: PathBuf,
    parent_identity: DirectoryIdentity,
    names_alias: bool,
}

impl RecoveryDestination {
    /// Check that `output` is a file path outside `protected`, which is usually the store.
    ///
    /// Both paths are absolute. The directory of `output` must exist, and `protected` may not
    /// exist yet. Set `names_alias` if the volume treats the last components of both paths as the
    /// same name, for example because it ignores case.
    pub fn resolve(protected: &Path, output: &Path, names_alias: bool) -> Result<Self> {
        if !files::valid_absolute_path(protected) || !is_file_path(output) {
            return Err(INVALID.into());
        }
        let name = output.file_name().ok_or(INVALID)?;
        let parent = canonical_if_present(output.parent().ok_or(INVALID)?)?.ok_or(INVALID)?;
        let mut destination = Self {
            protected: protected.to_owned(),
            protected_identity: None,
            path: parent.join(name),
            parent_identity: directory_identity(&parent)?,
            parent,
            names_alias,
        };
        destination.protected_identity = destination.check_outside_protected()?;
        Ok(destination)
    }

    /// The resolved output path.
    pub fn path(&self) -> &Path {
        &self.path
    }

    /// Write a recovery copy, replacing a regular file that is already there.
    ///
    /// `check` runs once the new file is complete but not yet in place, and can cancel the export.
    pub fn write<E: From<Error>>(
        &self,
        payload: &[u8],
        max_payload_bytes: usize,
        check: impl FnOnce() -> Result<(), E>,
    ) -> Result<(), E> {
        check_payload_size(payload.len(), max_payload_bytes)?;
        self.recheck()?;
        if files::exists(&self.path)? && files::regular(&self.path).is_err() {
            return Err(Error::from(INVALID).into());
        }
        let staged = stage(&self.parent, payload)?;
        check()?;
        self.recheck()?;
        files::atomic_replace(&staged, &self.path)?;
        Ok(())
    }

    /// Like [`RecoveryDestination::write`], but fail with [`ErrorKind::DestinationExists`] instead
    /// of replacing anything.
    pub fn create<E: From<Error>>(
        &self,
        payload: &[u8],
        max_payload_bytes: usize,
        check: impl FnOnce() -> Result<(), E>,
    ) -> Result<(), E> {
        check_payload_size(payload.len(), max_payload_bytes)?;
        self.recheck()?;
        let staging = self.staging_directory()?;
        let staged = stage(staging.path(), payload)?;
        check()?;
        self.recheck()?;
        persist_new_or(staged, &self.path, ErrorKind::DestinationExists)?;
        drop(staging);
        files::sync_directory(&self.parent)?;
        Ok(())
    }

    fn staging_directory(&self) -> Result<tempfile::TempDir> {
        let mut builder = tempfile::Builder::new();
        builder.prefix(".configuration-recovery-");
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            builder.permissions(fs::Permissions::from_mode(0o700));
        }
        Ok(builder.tempdir_in(&self.parent)?)
    }

    fn recheck(&self) -> Result<()> {
        let protected_identity = self.check_outside_protected();
        if directory_identity(&self.parent).ok() != Some(self.parent_identity) {
            return Err(ErrorKind::DestinationChanged.into());
        }
        let protected_identity = protected_identity?;
        if self.protected_identity.is_some() && self.protected_identity != protected_identity {
            return Err(ErrorKind::DestinationChanged.into());
        }
        Ok(())
    }

    fn check_outside_protected(&self) -> Result<Option<DirectoryIdentity>> {
        let mut protected_identity = None;
        if let Some(protected) = canonical_if_present(&self.protected)? {
            if self.path == protected {
                return Err(INVALID.into());
            }
            if fs::symlink_metadata(&protected)?.is_dir() {
                let identity = directory_identity(&protected)?;
                // Different spellings can identify the same directory on disk.
                for ancestor in self.parent.ancestors() {
                    if directory_identity(ancestor)? == identity {
                        return Err(INVALID.into());
                    }
                }
                protected_identity = Some(identity);
            }
        }
        if (self.names_alias || self.protected.file_name() == self.path.file_name())
            && let Some(parent) = self.protected.parent()
            && let Some(parent) = canonical_if_present(parent)?
            && directory_identity(&parent)? == self.parent_identity
        {
            return Err(INVALID.into());
        }
        Ok(protected_identity)
    }
}

fn is_file_path(path: &Path) -> bool {
    // Path components discard trailing separators and '/.'.
    let bytes = path.as_os_str().as_encoded_bytes();
    files::valid_absolute_path(path)
        && path.file_name().is_some()
        && !bytes.ends_with(b"/")
        && !bytes.ends_with(b"/.")
        && !(cfg!(windows) && (bytes.ends_with(b"\\") || bytes.ends_with(b"\\.")))
}

fn canonical_if_present(path: &Path) -> io::Result<Option<PathBuf>> {
    match path.canonicalize() {
        Ok(path) => Ok(Some(path)),
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(None),
        Err(error) => Err(error),
    }
}

#[cfg(unix)]
fn directory_identity(path: &Path) -> Result<DirectoryIdentity> {
    use std::os::unix::fs::MetadataExt;

    let metadata = fs::symlink_metadata(path)?;
    if !metadata.is_dir() {
        return Err(INVALID.into());
    }
    Ok((metadata.dev(), metadata.ino().into()))
}

#[cfg(windows)]
fn directory_identity(path: &Path) -> Result<DirectoryIdentity> {
    use std::{
        mem::{MaybeUninit, size_of},
        os::windows::{
            fs::{MetadataExt, OpenOptionsExt},
            io::AsRawHandle,
        },
    };
    use windows_sys::Win32::Storage::FileSystem::{
        FILE_ATTRIBUTE_REPARSE_POINT, FILE_FLAG_BACKUP_SEMANTICS, FILE_FLAG_OPEN_REPARSE_POINT,
        FILE_ID_INFO, FILE_READ_ATTRIBUTES, FileIdInfo, GetFileInformationByHandleEx,
    };

    let file = fs::OpenOptions::new()
        .access_mode(FILE_READ_ATTRIBUTES)
        .custom_flags(FILE_FLAG_BACKUP_SEMANTICS | FILE_FLAG_OPEN_REPARSE_POINT)
        .open(path)?;
    let metadata = file.metadata()?;
    if !metadata.is_dir() || metadata.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT != 0 {
        return Err(INVALID.into());
    }
    let mut info = MaybeUninit::<FILE_ID_INFO>::uninit();
    // The handle is live and the buffer matches the selected information class.
    if unsafe {
        GetFileInformationByHandleEx(
            file.as_raw_handle(),
            FileIdInfo,
            info.as_mut_ptr().cast(),
            size_of::<FILE_ID_INFO>() as u32,
        )
    } == 0
    {
        return Err(io::Error::last_os_error().into());
    }
    // The successful call initialized the buffer.
    let info = unsafe { info.assume_init() };
    Ok((
        info.VolumeSerialNumber,
        u128::from_ne_bytes(info.FileId.Identifier),
    ))
}

#[cfg(not(any(unix, windows)))]
fn directory_identity(_: &Path) -> Result<DirectoryIdentity> {
    Err(ErrorKind::Io.into())
}
