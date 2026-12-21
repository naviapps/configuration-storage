//! Opaque configuration snapshots with transactional writes and non-destructive recovery.
mod candidates;
mod filesystem;
#[cfg(feature = "legacy-sqlite")]
mod legacy_sqlite;
mod native_snapshot;
mod record;
mod recovery;
mod snapshot;
pub use recovery::{
    RecoveryCopy, RecoveryDestination, create_recovery_copy, read_recovery_copy,
    validate_recovery_copy_configuration, write_recovery_copy,
};
mod store;

use serde::{Deserialize, Serialize};
use std::path::PathBuf;
pub use store::{CheckpointAction, ConfigurationStore};

pub const MAXIMUM_PAYLOAD_BYTES: usize = 64 * 1024 * 1024;
pub const MAXIMUM_CANDIDATES_PER_PAGE: usize = 256;
/// Maximum raw bytes for one family copy or recovery fingerprint.
pub const MAXIMUM_RAW_RECOVERY_BYTES: u64 = 256 * 1024 * 1024;

fn hash_length_prefixed(hash: &mut sha2::Sha256, bytes: &[u8]) {
    use sha2::Digest;
    hash.update((bytes.len() as u64).to_le_bytes());
    hash.update(bytes);
}

fn digest_hex(digest: [u8; 32]) -> String {
    use std::fmt::Write;
    let mut formatted = String::with_capacity(2 * digest.len());
    for byte in digest {
        write!(formatted, "{byte:02x}").expect("formatting into a string cannot fail");
    }
    formatted
}

#[derive(Clone, Debug)]
pub struct Configuration {
    pub directory: PathBuf,
    pub owner: String,
    pub maximum_payload_bytes: usize,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub enum ErrorCode {
    InvalidConfiguration,
    /// Existing-only admission found no managed root.
    StoreMissing,
    OwnerMismatch,
    InvalidStoredData,
    /// The stored snapshot format or container version is unsupported.
    UnsupportedFormatVersion,
    /// A legacy SQLite store or checkpoint requires the `legacy-sqlite` feature.
    LegacyMigrationRequired,
    Conflict,
    Busy,
    NotInitialized,
    BackupMissing,
    BackupChanged,
    IoFailure,
    InvalidRecoveryCopy,
    /// The selected path is invalid or overlaps a protected configuration path.
    InvalidRecoveryDestination,
    /// A directory retained for recovery publication changed or disappeared.
    RecoveryDestinationChanged,
    UnsupportedRecoveryVersion,
    RestoreChanged,
    SnapshotCandidateMissing,
    RawRecoveryLimitExceeded,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Failure {
    pub code: ErrorCode,
    pub recovery_directory: Option<PathBuf>,
}
impl Failure {
    pub fn new(code: ErrorCode) -> Self {
        Self {
            code,
            recovery_directory: None,
        }
    }
}
impl std::fmt::Display for Failure {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self.code {
            ErrorCode::InvalidRecoveryDestination => {
                f.write_str("Output must be an absolute file path outside the protected configuration directory.")
            }
            ErrorCode::RecoveryDestinationChanged => {
                f.write_str("Source or output directory changed during export.")
            }
            code => write!(f, "{code:?}"),
        }
    }
}
impl std::error::Error for Failure {}
impl From<std::io::Error> for Failure {
    fn from(_: std::io::Error) -> Self {
        Self::new(ErrorCode::IoFailure)
    }
}
#[cfg(feature = "legacy-sqlite")]
impl From<rusqlite::Error> for Failure {
    fn from(error: rusqlite::Error) -> Self {
        use rusqlite::ErrorCode as SqliteCode;
        if matches!(
            error,
            rusqlite::Error::InvalidColumnType(..)
                | rusqlite::Error::IntegralValueOutOfRange(..)
                | rusqlite::Error::FromSqlConversionFailure(..)
                | rusqlite::Error::Utf8Error(..)
                | rusqlite::Error::QueryReturnedNoRows
        ) {
            return Self::new(ErrorCode::InvalidStoredData);
        }
        Self::new(match error.sqlite_error_code() {
            Some(SqliteCode::DatabaseBusy | SqliteCode::DatabaseLocked) => ErrorCode::Busy,
            Some(SqliteCode::DatabaseCorrupt | SqliteCode::NotADatabase) => {
                ErrorCode::InvalidStoredData
            }
            _ => ErrorCode::IoFailure,
        })
    }
}

/// The verified state of a store. An empty payload is still initialized.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Snapshot {
    Uninitialized,
    Initialized(InitializedSnapshot),
}

/// Opaque bytes and their content-bound editing generation.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct InitializedSnapshot {
    pub generation: String,
    pub payload: Vec<u8>,
}

#[derive(Clone, Debug, PartialEq)]
pub struct BackupSnapshot {
    pub snapshot: InitializedSnapshot,
    pub token: String,
    pub modified_at: f64,
}

/// A captured checkpoint (or its absence) and the revision required for rotation.
/// Hosts validate the returned opaque payload before using this preparation's token.
#[derive(Clone, Debug, PartialEq)]
pub struct BackupPreparation {
    pub backup: Option<BackupSnapshot>,
    pub token: String,
}

/// The managed location of a candidate, independent of its payload and editing generation.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum SnapshotCandidateSource {
    Generation,
    Backup,
}

/// Unverified file reference. Selection is scoped to the candidate source.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SnapshotCandidateReference {
    pub id: String,
    pub source: SnapshotCandidateSource,
    pub is_selected: Option<bool>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SnapshotCandidatePage {
    pub candidates: Vec<SnapshotCandidateReference>,
    pub next_cursor: Option<String>,
}

/// Verified immutable bytes from one managed file, before host semantic validation.
#[derive(Clone, Debug, PartialEq)]
pub struct SnapshotCandidate {
    pub id: String,
    pub source: SnapshotCandidateSource,
    pub snapshot: InitializedSnapshot,
    pub modified_at: f64,
    pub is_selected: Option<bool>,
}

/// Verified candidate bytes and the token that binds them to the current raw selection.
/// Hosts validate the payload and obtain explicit approval before restoring it.
#[derive(Debug)]
pub struct PreparedSnapshotRestore {
    pub payload: Vec<u8>,
    pub token: String,
}

/// A verified file revision and the result of inspecting its payload.
#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct SnapshotSummary<T> {
    pub id: String,
    pub generation: String,
    pub modified_at: f64,
    pub summary: T,
}

/// Summaries for one page of candidate references.
#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct SnapshotSummaryPage<T> {
    pub entries: Vec<SnapshotSummary<T>>,
    pub skipped: bool,
    pub next_cursor: Option<String>,
}

#[cfg(all(test, feature = "legacy-sqlite"))]
#[path = "../tests/fixtures/legacy.rs"]
mod legacy_fixture;
#[cfg(test)]
mod tests;
