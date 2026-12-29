# Backup and recovery

Use the [SDK overview](../README.md) to open a store. For recovery tools, prefer
`open_existing` so a missing directory cannot become a new store.

| Goal                                              | Start here                                                            |
| ------------------------------------------------- | --------------------------------------------------------------------- |
| Checkpoint an accepted primary                    | [Backup validation and restore](#backup-validation-and-restore)       |
| Replace a damaged checkpoint and retain its files | [Reconstruct a damaged checkpoint](#reconstruct-a-damaged-checkpoint) |
| Find and restore an older managed snapshot        | [Inspect retained snapshots](#inspect-retained-snapshots)             |
| Export a draft or import from a file              | [Portable recovery copies](#portable-recovery-copies)                 |
| Convert a legacy SQLite store                     | [Storage upgrade](#storage-upgrade)                                   |

The host validates the exact reviewed payload against its own schema and
decides whether to proceed. The code examples use application-supplied
validation, approval and display functions. Preserve pending edits before
switching an editing session to a restored snapshot. Treat generations, candidate
IDs, cursors and review tokens as opaque. Keep a token with its review and use it
for its intended call. If the selection changes or a library upgrade invalidates
a token, obtain and validate a fresh review before retrying.

## Backup validation and restore

Use a primary generation the host has already accepted. The two-step backup
API lets the host validate the held checkpoint or approve its absence before
publication, including when the checkpoint already matches the primary.

```rust
let preparation = store.prepare_backup(expected_generation)?;
let held = preparation
    .backup
    .as_ref()
    .map(|backup| backup.snapshot.payload.as_slice());
approve_checkpoint_rotation(held)?;
let checkpoint = store.create_backup(expected_generation, &preparation.token)?;
```

The outer `BackupPreparation::token` authorizes rotation. The nested
`BackupSnapshot::token` authorizes restoration. Rotation rechecks both raw
selections, including an absent checkpoint and changes that reuse a generation.
A stale primary generation during preparation reports `Conflict`. Changed
selections or a wrong-purpose token can report `BackupChanged`. Publication can
also report `Conflict` if readback no longer matches the bytes and generation it
wrote. A checkpoint already equal to the primary needs no write.

Use `refresh_checkpoint` to combine review and publication when the application
has a standing policy for checkpoint creation and damage. Its callback runs
outside the store lease on a storage-verified checkpoint. Return
`Ok(CheckpointAction::Rotate)` to replace it,
`Ok(CheckpointAction::Rebuild)` to publish a fresh checkpoint while retaining
the old one, or an error to stop. The error type must implement
`From<configuration_storage::Failure>`. The callback is skipped on a missing
checkpoint and on storage damage reported as `InvalidStoredData` during capture.
The SDK creates a checkpoint for an absent selection or attempts reconstruction
for that damage. Both paths recheck the captured identities before publication.
Ordinary rotation and refresh require native storage.

```rust
use configuration_storage::{CheckpointAction, Failure};

let checkpoint = store.refresh_checkpoint(expected_generation, |existing| {
    validate_payload(&existing.payload)?;
    Ok::<_, Failure>(CheckpointAction::Rotate)
})?;
```

To restore the selected checkpoint, read it even if the primary is damaged.
After validating and approving the held payload, use the token from that read.

```rust
let candidate = store.read_backup()?;
validate_payload(&candidate.snapshot.payload)?;
approve_restore(&candidate.snapshot.payload)?;
let restored = store.restore_backup(&candidate.token)?;
```

The SDK rechecks both raw selections at restoration. A replaced checkpoint or a
newer primary write invalidates the old approval, even if the checkpoint's
payload and modification time are unchanged.

### Reconstruct a damaged checkpoint

Choose explicit reconstruction when the host needs to review the operation
before publishing. Validate the current primary and use its accepted
generation. Prepare before presenting the decision so any change after
preparation invalidates it.

```rust
let token = store.prepare_backup_rebuild(expected_generation)?;
approve_checkpoint_rebuild()?;
let checkpoint = store.rebuild_backup(expected_generation, &token)?;
```

The token binds the verified primary generation and both raw selections.
Reconstruction retains the previous checkpoint and its sidecars, preserves any
damaged selector before replacing it, and selects a fresh, verified checkpoint.
A readable checkpoint from a foreign owner or in an unsupported format blocks
reconstruction. A missing selector with retained versioned checkpoints
requires review. For old fixed-name SQLite checkpoints without a selector,
ordinary desktop metadata such as `.DS_Store`, `desktop.ini` and `Thumbs.db`
does not change selection. Other unexpected entries can make it ambiguous.

### Retained data

A restore writes a fresh generation and keeps previous generation files.
Ordinary saves update the selected file, so retention does not provide per-save
history. A missing or corrupt selector requires explicit recovery. Keep the
original data and use [candidate inspection](#inspect-retained-snapshots) to
choose a snapshot. Recognized private staging files from an interrupted first
write are left in place and can allow a first-save retry. Published snapshots
or unexpected entries without a selector require review.

Before replacing an existing primary selection or a damaged checkpoint selector,
the SDK must be able to retain and verify the reviewed selector bytes. Capture
failure leaves the selection in place. Raw recovery captures preserve source bytes
and permissions, including applicable SQLite main, journal, WAL and SHM files.
The SDK reuses a complete verified capture of the same raw bytes, keeps a
separate capture when the source changes, and leaves modified captures untouched.
A `Failure::recovery_directory` points to evidence for inspection. Use a
verified checkpoint, a verified candidate or a verified portable copy as the
source of an approved restore.

## Inspect retained snapshots

`list_snapshot_candidates(limit, after, source)` returns unverified references
to the managed generation and checkpoint files. Use `None` to scan both
locations or scope the query to `Some(SnapshotCandidateSource::Generation)`
or `Some(SnapshotCandidateSource::Backup)`. A scoped query accepts cursors from
that source and can still inspect it if the other location fails enumeration.
An absent directory is empty, and an unscoped query fails if either directory
cannot be enumerated. Unknown names, symbolic links and directories are omitted.

```rust
use configuration_storage::SnapshotCandidateSource;

let source = Some(SnapshotCandidateSource::Backup);
let page = store.list_snapshot_candidates(64, None, source)?;
for reference in &page.candidates {
    display_candidate_reference(reference);
}
// Use page.next_cursor.as_deref() in the next call with the same source.
```

The page limit is 1 through `MAXIMUM_CANDIDATES_PER_PAGE` (256). Results are
ordered by ID. Each call is individually locked. Start again from the first
page to rescan after concurrent changes. `is_selected` is `None` when selection
cannot be determined for that source.

When the host has only a candidate ID, use `review_snapshot_candidate` to
prepare a restore review. The SDK verifies the candidate and binds the returned
bytes to the current raw selection under one store lease. Validate those exact
bytes against the host schema and obtain explicit approval before restoring.

```rust
let review = store.review_snapshot_candidate(candidate_id)?;
validate_payload(&review.payload)?;
approve_restore(&review.payload)?;
let restored = store.restore_snapshot(&review.payload, &review.token)?;
```

Use `read_snapshot_candidate` for read-only inspection. It verifies ownership,
format and payload integrity independently of the selector.

Use `summarize_snapshot_candidates` for a list that needs information decoded
from the payload. The callback runs outside the lease and returns `Some(summary)`
for accepted bytes or `None` to skip them. Missing, unreadable, uninitialized or
rejected records set `skipped`. Keep advancing with `next_cursor` when a page has
no accepted entries. Recheck the chosen snapshot before approval.

```rust
let page = store.summarize_snapshot_candidates(64, None, source, summarize_payload)?;
let selected = choose_summary(&page.entries)?;
let review = store.prepare_snapshot_candidate_restore(
    &selected.id,
    &selected.generation,
    selected.modified_at,
)?;
validate_payload(&review.payload)?;
approve_restore(&review.payload)?;
let restored = store.restore_snapshot(&review.payload, &review.token)?;
```

Pass the generation and exact `modified_at` from the displayed read or summary
to `prepare_snapshot_candidate_restore` to detect changes since display. It
re-reads the candidate under the lease and binds its bytes to the current raw
selection. For either workflow, start a new review if preparation or restoration
reports `RestoreChanged`.

Backup, candidate and portable-copy reads expose the file's modification time
as finite fractional Unix seconds in `modified_at`, including negative values
for dates before 1970. On macOS, inspection can acquire the exclusive lock
through a read-only handle when opening the existing lock for writing is
denied. This leaves the lock file untouched. Contention can still report
`Busy`.

## Portable recovery copies

Export an accepted draft even if the primary cannot be written. Use
`RecoveryDestination::resolve` with the protected configuration directory and
an absolute output path. The output parent must exist. On Unix and Windows,
the SDK compares directory identities to keep the destination outside the
protected path, including aliases. Set `names_alias` when the selected name may
alias the protected final name on the volume, such as a case variant of a
protected path that does not exist yet.

```rust
use configuration_storage::{Failure, RecoveryDestination, read_recovery_copy};

let limit = 16 * 1024 * 1024;
let destination = RecoveryDestination::resolve(
    configuration_directory,
    selected_path,
    names_alias,
)?;
approve_export(destination.path())?;
destination.write_copy::<Failure>(accepted_draft, limit, || Ok(()))?;
let copy = read_recovery_copy(destination.path(), limit)?;
```

`write_copy` can replace an existing regular file. Obtain host approval for
replacement. Use `create_copy` to require a new destination. It preserves any
existing entry and reports `io::ErrorKind::AlreadyExists` through an error type
that implements both `From<Failure>` and `From<std::io::Error>`, such as
`Box<dyn std::error::Error>`. Both methods run the supplied precondition after
staging and verifying the copy. A rejected precondition stops publication.
The methods recheck the directory identities before publishing.
`destination.recheck()` exposes the same directory check for
application workflows that need to verify the destination between steps.

Hosts that manage destination protection themselves can use the path-only
`create_recovery_copy` and `write_recovery_copy` functions. Use
`validate_recovery_copy_configuration` for argument preflight before decoding
or allocating payload bytes. It checks the absolute path syntax and byte
limit without filesystem access. Copy I/O requires a regular file or a new
file destination, rejects final symbolic links and requires a limit in 1 through
`MAXIMUM_PAYLOAD_BYTES` (64 MiB). Writes require an existing parent and reject
destinations spelled with a trailing separator or separator followed by a dot.

A portable copy preserves the exact bytes in a versioned envelope. Version 1
starts with `NVCSCOPY`, a little-endian 32-bit version and a little-endian 64-bit
payload length. A 32-byte SHA-256 digest follows, then the exact payload bytes.
The digest covers `configuration-storage-recovery-copy-v1`, a zero byte, the
preceding 20 header bytes and the payload. The application supplies identity
and schema validation.

Validate the held copy payload before preparing the restore, then approve
that exact payload and commit. This same API accepts validated bytes from an
application-specific file or an in-memory draft.

```rust
validate_payload(&copy.payload)?;
let token = store.prepare_restore(&copy.payload)?;
approve_restore(&copy.payload)?;
let restored = store.restore_snapshot(&copy.payload, &token)?;
```

Use `restore_snapshot_generation` with the same bytes and token if the
application already holds the payload and only needs the new generation.
A changed payload or raw primary selection reports `RestoreChanged`. A source
file change after the read leaves the held bytes intact. Copy I/O leaves the
primary store untouched.

## Errors and compatibility

Use `Failure::code` to select the host's response and localized message.
`Failure::recovery_directory` is optional. The display text is intended for
diagnostics.

| Code                                                             | Handling                                                                                               |
| ---------------------------------------------------------------- | ------------------------------------------------------------------------------------------------------ |
| `InvalidConfiguration`                                           | Check owner, paths, limits and opaque arguments.                                                       |
| `StoreMissing`                                                   | Existing-only admission found no managed root.                                                         |
| `OwnerMismatch`, `InvalidStoredData`, `UnsupportedFormatVersion` | Preserve existing data. Investigate ownership, selection, corruption or format support before writing. |
| `LegacyMigrationRequired`                                        | Enable legacy inspection and upgrade or explicitly recover the legacy selection.                       |
| `Busy`, `IoFailure`                                              | Check contention, permissions and filesystem availability before retrying.                             |
| `Conflict`                                                       | Reload and reconcile the edit or recheck checkpoint preparation.                                       |
| `NotInitialized`, `BackupMissing`, `SnapshotCandidateMissing`    | The requested primary, checkpoint or candidate is absent.                                              |
| `BackupChanged`, `RestoreChanged`                                | Read and approve the new selection before retrying.                                                    |
| `InvalidRecoveryCopy`, `UnsupportedRecoveryVersion`              | Reject the malformed, oversized, corrupt or unsupported portable copy.                                 |
| `InvalidRecoveryDestination`, `RecoveryDestinationChanged`       | Choose or recheck the output path outside protected configuration.                                     |
| `RawRecoveryLimitExceeded`                                       | Preserve the source and inspect it manually.                                                           |

### Storage upgrade

Close older writers before upgrading. Regular saves require a native primary.
Checkpoint rotation and refresh also require a native checkpoint if one is
selected. A default build can edit a native primary while preserving a legacy
checkpoint. Listing a native store can expose references to both formats.
Enable `legacy-sqlite` to open legacy ownership or read legacy records.

SQLite can recover journal, WAL and SHM data on a verified private copy, leaving
the original family untouched. Inspection rejects rollback journals that
reference external super-journal files. The SDK's write and restore checks
still apply to an inspected record before publication.

A Rust application with `legacy-sqlite` can call `store.migrate_legacy()?` after
opening the owned store with the same directory, owner and limit used by the
host. A reviewed restore or checkpoint rebuild can also transition a legacy
store to the native format.

Follow the [Rust toolchain setup](../README.md#rust-toolchain) and install a C
compiler for bundled SQLite. Until the first crates.io release, install from
the same published Git revision used by the host. Substitute its full commit SHA.

```sh
cargo install --locked --git https://github.com/naviapps/configuration-storage.git --rev '<FULL_PUBLISHED_COMMIT_SHA>' --features legacy-sqlite --bin configuration-storage-migrate
```

Once version 0.1.0 is published, install the matching registry release:

```sh
cargo install --locked configuration-storage --version '=0.1.0' --features legacy-sqlite --bin configuration-storage-migrate
```

For local development, use `cargo install --locked --path . --features legacy-sqlite`
from the matching SDK checkout.

Supply the absolute managed directory and the host's owner and payload limit
in bytes. On Windows, substitute paths such as `C:\absolute\store` and
`C:\absolute\backup\configuration.copy`. Run `configuration-storage-migrate
--help` for the command syntax.

```text
configuration-storage-migrate upgrade '/absolute/store' com.example.app 16777216
configuration-storage-migrate list '/absolute/store' com.example.app 16777216
configuration-storage-migrate list '/absolute/store' com.example.app 16777216 --source backup
configuration-storage-migrate list '/absolute/store' com.example.app 16777216 --source backup '<CURSOR>'
configuration-storage-migrate export '/absolute/store' com.example.app 16777216 '<CANDIDATE_ID>' '/absolute/backup/configuration.copy'
```

- `upgrade` verifies the selected legacy data before publication. It
  preserves payload bytes, editing generations and the original file families.
  An already selected native primary or checkpoint keeps its selection.
  When both need conversion, the primary commits first. Rerun the command
  after interruption to finish the checkpoint upgrade. An unreadable or
  ambiguous legacy selection requires explicit recovery.
- `list` prints tab-separated `candidate` rows with the opaque ID, source and
  selection status (`true`, `false` or `unknown`). It lists both catalogs by
  default. Use `--source generation` or `--source backup` to list one catalog,
  including when the other is unavailable. If a `next` row is present, pass its
  cursor as the final argument with the same source option as the preceding page.
- `export` verifies the chosen candidate and creates a portable recovery copy
  at a new absolute path outside the store. Its parent must exist. For an
  application-specific envelope, validate and encode the selected payload
  with the application's own tools.

## Raw recovery limits

A raw family read, capture or fingerprint has a limit of
`MAXIMUM_RAW_RECOVERY_BYTES` (256 MiB) per check. With no usable backup selector,
reconstruction fingerprints up to 1,024 managed snapshot and sidecar files
within that same budget. Unrelated entries are left untouched. Exceeding a
limit returns `RawRecoveryLimitExceeded` and preserves the originals for
inspection or manual recovery. The raw budget is independent of the configured
payload limit.
