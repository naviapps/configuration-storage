use std::{
    fs, io,
    path::{Path, PathBuf},
};

use super::{
    create_verified_copy, valid_recovery_file_path, validate_copy_payload, write_verified_copy,
};
use crate::{ErrorCode, Failure, filesystem};

const INVALID: ErrorCode = ErrorCode::InvalidRecoveryDestination;
const CHANGED: ErrorCode = ErrorCode::RecoveryDestinationChanged;

type DirectoryIdentity = (u64, u128);

/// A selected recovery-copy path with a directory identity retained for publication.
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
    /// Resolves an existing output parent without following the final file component.
    /// `protected` is an absolute configuration path that may be absent. A host
    /// can set `names_alias` if the final names are equivalent on the destination
    /// volume, including aliases of a protected directory yet to be created.
    pub fn resolve(protected: &Path, output: &Path, names_alias: bool) -> Result<Self, Failure> {
        if !filesystem::valid_absolute_path(protected) || !valid_recovery_file_path(output) {
            return Err(Failure::new(INVALID));
        }
        let name = output.file_name().ok_or_else(|| Failure::new(INVALID))?;
        let parent = canonical_if_present(output.parent().ok_or_else(|| Failure::new(INVALID))?)?
            .ok_or_else(|| Failure::new(INVALID))?;
        let mut destination = Self {
            protected: protected.to_owned(),
            protected_identity: None,
            path: parent.join(name),
            parent_identity: directory_identity(&parent)?,
            parent,
            names_alias,
        };
        destination.protected_identity = destination.check_protected_boundary()?;
        Ok(destination)
    }

    pub fn path(&self) -> &Path {
        &self.path
    }

    /// Verifies that the parent and any previously present protected directory
    /// still have their original identities and that the output remains outside.
    pub fn recheck(&self) -> Result<(), Failure> {
        let protected_identity = self.check_protected_boundary();
        if directory_identity(&self.parent).ok() != Some(self.parent_identity) {
            return Err(Failure::new(CHANGED));
        }
        let protected_identity = protected_identity?;
        if self.protected_identity.is_some() && self.protected_identity != protected_identity {
            return Err(Failure::new(CHANGED));
        }
        Ok(())
    }

    /// Writes a verified copy, replacing an existing regular file at the selected
    /// path. Invokes the caller's check after staging and rechecks the directory
    /// identities before replacement. The host authorizes any replacement.
    pub fn write_copy<E>(
        &self,
        payload: &[u8],
        maximum: usize,
        before_publish: impl FnOnce() -> Result<(), E>,
    ) -> Result<(), E>
    where
        E: From<Failure>,
    {
        validate_copy_payload(payload, maximum)?;
        self.recheck()?;
        write_verified_copy(&self.parent, &self.path, payload, maximum, || {
            before_publish()?;
            self.recheck()?;
            Ok(())
        })
    }

    /// Publishes a verified copy only if the selected entry is still absent.
    /// Invokes the caller's check after staging and rechecks the directory
    /// identities before publication. Reports an existing entry as
    /// `io::ErrorKind::AlreadyExists`.
    pub fn create_copy<E>(
        &self,
        payload: &[u8],
        maximum: usize,
        before_publish: impl FnOnce() -> Result<(), E>,
    ) -> Result<(), E>
    where
        E: From<Failure> + From<io::Error>,
    {
        validate_copy_payload(payload, maximum)?;
        self.recheck()?;
        create_verified_copy(&self.parent, &self.path, payload, maximum, || {
            before_publish()?;
            self.recheck()?;
            Ok(())
        })
    }

    fn check_protected_boundary(&self) -> Result<Option<DirectoryIdentity>, Failure> {
        let mut protected_identity = None;
        if let Some(protected) = canonical_if_present(&self.protected)? {
            if self.path == protected {
                return Err(Failure::new(INVALID));
            }
            if fs::symlink_metadata(&protected)?.is_dir() {
                let identity = directory_identity(&protected)?;
                // Different spellings can identify the same directory on disk.
                for ancestor in self.parent.ancestors() {
                    if directory_identity(ancestor)? == identity {
                        return Err(Failure::new(INVALID));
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
            return Err(Failure::new(INVALID));
        }
        Ok(protected_identity)
    }
}

fn canonical_if_present(path: &Path) -> io::Result<Option<PathBuf>> {
    match path.canonicalize() {
        Ok(path) => Ok(Some(path)),
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(None),
        Err(error) => Err(error),
    }
}

#[cfg(unix)]
fn directory_identity(path: &Path) -> Result<DirectoryIdentity, Failure> {
    use std::os::unix::fs::MetadataExt;

    let metadata = fs::symlink_metadata(path)?;
    if !metadata.is_dir() {
        return Err(Failure::new(INVALID));
    }
    Ok((metadata.dev(), metadata.ino().into()))
}

#[cfg(windows)]
fn directory_identity(path: &Path) -> Result<DirectoryIdentity, Failure> {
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
        return Err(Failure::new(INVALID));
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
fn directory_identity(_: &Path) -> Result<DirectoryIdentity, Failure> {
    Err(Failure::new(ErrorCode::IoFailure))
}
