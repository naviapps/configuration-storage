use std::{
    fmt, io,
    path::{Path, PathBuf},
};

/// Why a storage operation failed.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
#[cfg_attr(feature = "serde", derive(serde::Serialize))]
#[cfg_attr(feature = "serde", serde(rename_all = "camelCase"))]
#[non_exhaustive]
pub enum ErrorKind {
    /// An option, path, size, generation or snapshot ID is malformed.
    InvalidInput,
    /// The store directory does not exist.
    StoreNotFound,
    /// The directory belongs to another owner, or holds files that no store claimed.
    OwnerMismatch,
    /// Stored data is missing, corrupt or ambiguous. Nothing was replaced.
    Damaged,
    /// The data was written by a newer format.
    UnsupportedVersion,
    /// The store or its backup still uses SQLite and has to be migrated.
    LegacyFormat,
    /// The store no longer holds the expected generation.
    Conflict,
    /// Another process or thread is using the store.
    Busy,
    /// Nothing has been saved yet.
    NotInitialized,
    /// There is no backup.
    BackupNotFound,
    /// The listed snapshot is gone.
    SnapshotNotFound,
    /// The reviewed files changed before the operation could finish.
    Changed,
    /// The file is not an intact recovery copy.
    InvalidRecoveryCopy,
    /// The output path is unusable or lies inside the protected directory.
    InvalidDestination,
    /// The output or protected directory was replaced.
    DestinationChanged,
    /// The output path is already taken.
    DestinationExists,
    /// The files exceed the limit for a raw copy or comparison.
    TooLarge,
    /// The file system reported an error.
    Io,
}

impl fmt::Display for ErrorKind {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            Self::InvalidInput => "invalid storage input",
            Self::StoreNotFound => "configuration store not found",
            Self::OwnerMismatch => "directory is not owned by this configuration store",
            Self::Damaged => "stored configuration is damaged",
            Self::UnsupportedVersion => "unsupported configuration format version",
            Self::LegacyFormat => "legacy SQLite configuration must be migrated",
            Self::Conflict => "configuration changed since it was loaded",
            Self::Busy => "configuration store is busy",
            Self::NotInitialized => "configuration store is empty",
            Self::BackupNotFound => "configuration backup not found",
            Self::SnapshotNotFound => "configuration snapshot not found",
            Self::Changed => "configuration files changed during the operation",
            Self::InvalidRecoveryCopy => "invalid recovery copy",
            Self::InvalidDestination => {
                "output must be an absolute file path outside the protected directory"
            }
            Self::DestinationChanged => "output or protected directory changed during export",
            Self::DestinationExists => "output already exists",
            Self::TooLarge => "configuration files are too large to inspect",
            Self::Io => "configuration storage I/O failed",
        })
    }
}

/// A failed storage operation.
#[derive(Debug)]
pub struct Error {
    kind: ErrorKind,
    source: Option<Box<dyn std::error::Error + Send + Sync>>,
    recovery_directory: Option<PathBuf>,
}

impl Error {
    pub(crate) fn with_source(
        kind: ErrorKind,
        source: impl Into<Box<dyn std::error::Error + Send + Sync>>,
    ) -> Self {
        Self {
            kind,
            source: Some(source.into()),
            recovery_directory: None,
        }
    }

    pub(crate) fn with_recovery_directory(mut self, directory: Option<PathBuf>) -> Self {
        if self.recovery_directory.is_none() {
            self.recovery_directory = directory;
        }
        self
    }

    /// The reason to match on.
    pub fn kind(&self) -> ErrorKind {
        self.kind
    }

    /// Where the damaged files were copied for inspection, if they were.
    pub fn recovery_directory(&self) -> Option<&Path> {
        self.recovery_directory.as_deref()
    }
}

impl fmt::Display for Error {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        self.kind.fmt(f)
    }
}

impl std::error::Error for Error {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        self.source
            .as_deref()
            .map(|source| source as &(dyn std::error::Error + 'static))
    }
}

impl From<ErrorKind> for Error {
    fn from(kind: ErrorKind) -> Self {
        Self {
            kind,
            source: None,
            recovery_directory: None,
        }
    }
}

impl From<io::Error> for Error {
    fn from(error: io::Error) -> Self {
        Self::with_source(ErrorKind::Io, error)
    }
}
