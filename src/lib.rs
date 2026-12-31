//! Crash-safe storage for one opaque configuration document.
//!
//! A [`Store`] owns a directory and keeps the current bytes, one backup and the files that earlier
//! restores replaced. Every save names the [`Generation`] it was based on, so a stale editor gets
//! [`ErrorKind::Conflict`] instead of overwriting newer data. Unreadable data is never replaced
//! without a [`Review`].
#![warn(missing_docs)]

mod backup;
mod destination;
mod error;
mod files;
mod format;
#[cfg(feature = "legacy-sqlite")]
mod legacy;
#[cfg(feature = "legacy-sqlite")]
mod migration;
mod publish;
mod recovery_copy;
mod restore;
mod snapshot;
mod snapshots;
mod store;

pub use backup::BackupAction;
pub use destination::RecoveryDestination;
pub use error::{Error, ErrorKind};
pub use recovery_copy::RecoveryCopy;
pub use restore::Review;
pub use snapshot::{Generation, Snapshot};
pub use snapshots::{
    RetainedSnapshot, SnapshotPage, SnapshotRef, SnapshotSource, SnapshotSummary,
    SnapshotSummaryPage,
};
pub use store::{Options, Store};

/// The largest payload a store or recovery copy can hold: 64 MiB.
pub const MAX_PAYLOAD_BYTES: usize = 64 * 1024 * 1024;
/// The most snapshots one page can list.
pub const MAX_PAGE_SIZE: usize = 256;

type Result<T, E = Error> = std::result::Result<T, E>;

#[cfg(doctest)]
#[doc = include_str!("../README.md")]
struct Readme;

#[cfg(all(test, feature = "legacy-sqlite"))]
#[path = "../tests/integration/legacy_fixture.rs"]
mod legacy_fixture;
#[cfg(test)]
mod tests;
