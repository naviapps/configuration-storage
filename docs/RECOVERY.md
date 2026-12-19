# Backup and recovery

The host decodes and validates the opaque payload, decides when recovery is appropriate, and
obtains approval before writing. Keep existing data and pending in-memory
edits through that decision.

See the [SDK overview](../README.md) for store setup.

## Backup validation and restore

Call `store.prepare_backup(expected_generation)` with the accepted primary
generation. Validate the exact bytes in `preparation.backup` when it holds a
checkpoint. After the host approves the held checkpoint or its absence, call
`store.create_backup(expected_generation, &preparation.token)`.

`store.refresh_checkpoint(expected_generation, validate_existing)` combines
capture and publication. The validator runs outside the storage lease
and can reject the checkpoint, rotate it, or request fresh reconstruction
that retains the old files. This operation also reconstructs damaged storage.
Publication rechecks the raw selection reviewed for either decision.

To restore, call `store.read_backup()` and validate the returned
`candidate.snapshot.payload` against the host schema. After approval, call
`store.restore_backup(&candidate.token)`. The SDK rejects stale approval.

Backup preparation holds the verified checkpoint or its absence together with
an outer rotation token under the root lock. Validate any held payload before
passing that token with the expected generation to the creation operation. The
commit rechecks raw primary and backup identities, including an absent backup and
reuse of the same generation. A stale generation at preparation reports `Conflict`.
A changed identity or stale or wrong-purpose token reports `BackupChanged`.
Publication reports `Conflict` if the selected checkpoint's verified readback no
longer matches the generation and bytes it wrote.
Prepare and validate again before retrying. Preparation leaves the checkpoint
and host editing baseline unchanged.
Library upgrades can invalidate outstanding review tokens.

Creating a native checkpoint writes the verified payload and its editing generation
to a fresh record before publication. A healthy native checkpoint can be atomically
replaced in place. A checkpoint already equal to the primary needs no write.

The backup's own token authorizes restoration. Reading a backup verifies a
private copy and rechecks the exact primary and backup selections before
returning a token bound to both. This can succeed
even when the selected primary is damaged. After the host validates the held
payload, restoring rechecks both identities under the root lock. A replaced
backup or newer primary write reports `BackupChanged`. Read and validate again
if the selection changes. Even when the backup's bytes and timestamp are
unchanged, a selection change invalidates its earlier token.

Backups, candidates and recovery copies expose the filesystem modification time
as signed fractional Unix seconds in `modified_at`, including dates before 1970.

### Retained data

Restore selects a fresh snapshot and write generation while retaining every previous
generation file. Older writer baselines remain stale. Raw file families are preserved
before automatic recovery where necessary; an error's `recovery_directory` identifies raw
evidence, not a verified logical backup. A corrupt, foreign, missing selected or newer-format
store must not be replaced by a seed or an empty snapshot.
Before an initial save, Rust rechecks that the root still has no selected or
retained data and publishes the first selector without replacing an existing entry.
A competing initialization reports `Conflict`. Retained data without a valid
selection reports `InvalidStoredData` and requires an explicit recovery decision.
An interrupted write can leave private `.generation-*` staging directories in
`GenerationsV2`. A first-save retry can proceed past empty staging directories or
one temporary file per directory with the reserved names. The original
staging bytes stay in place and can be copied for manual inspection. Unexpected
entries or a published snapshot with no selector still require explicit recovery.
Before explicit restoration replaces an existing selection, Rust retains
its exact raw selector family, including malformed, non-text or oversized bytes.
The retained selector must match the selector bound to the caller's restore
token. A failed capture prevents publication and preserves the primary selection
and retained files.
Rust prepares the replacement snapshot privately, then verifies the fresh generation
before selecting it. If a competing write changes that file or adds a sidecar,
restoration stops and retains the competing files for inspection. Failed restoration
only removes a fresh file whose staged bytes still match and whose sidecars
are absent, provided the selector cannot refer to it.
Raw captures use private new files and leave the source bytes and permissions unchanged,
including when the source is read-only.
Captures bind the exact file family, including missing journal/WAL/SHM members.
Repeated failures reuse a content-verified complete capture of the same raw bytes;
changed bytes retain a separate capture. Backup failures capture the backup family,
not a healthy primary. Captures are evidence, never application-validated checkpoints.
Verified reuse creates no staging copy and rewrites no captured files; it remains
available when the recovery directory no longer permits new files. Modified retained
captures are rejected and never overwritten automatically.

### Reconstruct a damaged checkpoint

Ordinary backup creation requires a healthy checkpoint or its recorded absence.
To reconstruct an invalid checkpoint, validate the current primary payload
and obtain the host's approval. Call
`store.prepare_backup_rebuild(expected_generation)`, then pass the returned
token to `store.rebuild_backup(expected_generation, &token)`.

Preparation and publication require the same verified primary generation. The token
also binds the raw primary selection and backup selector/family. Changes require a
fresh review (`BackupChanged` for a stale review, including a newer primary write).
Preparation rejects a mismatched primary generation with `Conflict`. Rust checks
the selected checkpoint's owner and format in a private copy of the reviewed files,
including the SQLite journal, WAL and SHM for an old checkpoint.
A readable foreign owner or unsupported format
prevents both preparation and publication.
The host owns whether reconstruction is appropriate and how to report its failure.

In a native store reconstruction publishes a verified, synced
`BackupsV2/<UUID>.snapshot` and atomically selects it through `active-backup-v2`.
Rust rechecks the reviewed revision after syncing the fresh file and staged
selector, then attempts to publish the selector. It retains the previous file
and all sidecars
without opening them for recovery, moving them, or deleting them. Rust verifies
that its retained copy of a malformed selector matches the selector reviewed for
reconstruction before replacing it. A missing selector with retained versioned
checkpoints never adopts an arbitrary old file. Existing fixed-name
`Backups/snapshot.sqlite` checkpoints remain readable under the legacy selection rules.
Ordinary `.DS_Store`, `desktop.ini`
and `Thumbs.db` files leave the legacy selection and its review tokens intact.
Other unexpected entries still prevent adopting
the fixed-name checkpoint without a selector. Reconstruction retains the original
family and desktop metadata.

## Errors and compatibility

The SDK returns a `Failure` with an `ErrorCode` and an optional
`recovery_directory` path. Error messages contain the code and the host owns
localized explanations. `UnsupportedFormatVersion` identifies an unsupported
store or snapshot format.

`StoreMissing` is reserved for a root absent during existing-only admission.
It does not represent missing selected data, missing ownership or a missing lock.
Opening an existing store leaves snapshot validation to load and explicit recovery.

### Storage upgrade

New stores write `GenerationsV2/<UUID>.snapshot` and select it through
`active-generation-v2`. Subsequent saves atomically replace that verified file
with the same selector. The native record contains the owner identity, write nonce,
length and SHA-256 that binds the record to its opaque payload.

Use explicit migration to convert a legacy SQLite store. A reviewed restore or
checkpoint rebuild can also select native storage as part of recovery. These
operations use the same `store.lock`. Rust verifies a native snapshot and its
selector before atomically updating `store-owner` to the native format. The
versioned owner marker determines which selection is authoritative. Keep older
application versions closed during upgrade.

Ordinary save requires a native primary. Checkpoint rotation and refresh also
require any selected checkpoint to be native. A legacy selection is still
available for inspection with `legacy-sqlite` enabled. Migrate it or choose a
reviewed recovery operation before writing a new checkpoint.

The `legacy-sqlite` Cargo feature reads legacy stores and checkpoints. SQLite
recovers a privately verified copy, leaving its original file and sidecars in
place. Once a native checkpoint is selected, losing that selector requires
explicit recovery.

The default build refuses legacy ownership and refuses to review or supersede
a legacy checkpoint selection. It can still load and edit an initialized
native primary while preserving the old checkpoint. Native stores list both
formats as unverified candidate references. Reading a legacy candidate
requires `legacy-sqlite`.

Install the separate migration utility at the same reviewed SDK revision used
by the host, replacing `<FULL_PUBLISHED_COMMIT_SHA>` with that commit.

```sh
cargo install --locked --git https://github.com/naviapps/configuration-storage.git \
  --rev '<FULL_PUBLISHED_COMMIT_SHA>' --features legacy-sqlite \
  --bin configuration-storage-migrate
```

Close older writers first. Supply the absolute managed store directory and
the same owner and byte limit as the host.

```sh
configuration-storage-migrate upgrade /absolute/store com.example.app 16777216
configuration-storage-migrate list /absolute/store com.example.app 16777216
configuration-storage-migrate export /absolute/store com.example.app 16777216 \
  '<CANDIDATE_ID>' /absolute/backup/configuration.copy
```

`upgrade` verifies the selected legacy data before publication. It preserves
the bytes and editing identity of the primary and distinct checkpoint, leaves
the old SQLite families in place, and keeps an already selected native checkpoint.
An already native primary keeps its selection while its legacy checkpoint is
converted independently. When both records need conversion, the primary
commits first. If interrupted, rerun the command to finish selecting the checkpoint.

An unreadable or ambiguous legacy selection requires explicit recovery. The
`list` command shows independently inspectable candidate IDs and its optional
next cursor. Pass the cursor as the final argument to request the next page.
`export` reads the exact chosen candidate and writes a new portable recovery copy
outside the store. Existing files are kept. A host with a product-specific
recovery envelope must validate the selected payload and encode its own copy.

## Raw recovery limits

Raw snapshot families and selector fingerprints are limited to 256 MiB per check.
With no usable backup selector, reconstruction binds the selector and only the
managed database names and their sidecars: up to 1,024 members within the same
byte budget. Unrelated entries are left untouched. The check never authorizes a
rebuild using a partial fingerprint. A damaged selector must be captured before
it can be replaced. Exceeding a limit reports `RawRecoveryLimitExceeded`;
the originals stay in place for inspection or manual recovery. The payload limit
is independent.

## Inspect retained snapshots

Scope listing to the generation or backup source to inspect one managed
directory when the other cannot be enumerated. A scoped query
rejects cursors from the other source. Omitting the filter scans both and
returns an error if either scan fails, including a malformed managed directory.
A missing directory contributes no entries.

Restoring selects a new managed file and retains the previous file. Ordinary saves
update the selected file; this is not a history of every save. A lost or malformed
selector never authorizes adopting an arbitrary retained file. The host can instead
inspect owned generation and backup files without depending on the disk layout:

```rust
let page = store.list_snapshot_candidates(64, None, None)?;
for reference in &page.candidates {
    let candidate = store.read_snapshot_candidate(&reference.id)?;
    // Validate candidate.snapshot.payload with the host schema before review.
}
// Pass page.next_cursor.as_deref() as the next call's cursor.
```

Rust callers can use `summarize_snapshot_candidates` to project each verified
payload into a summary. The inspection marks unreadable, empty and rejected
candidates as skipped. The next cursor follows the scanned references even if
every candidate on the page was skipped.

An unscoped listing returns unverified references from both managed locations. A rebuild
retains the old backup, so it remains inspectable even if the latest backup or
primary is damaged. Each reference and read result has a `source` (`generation`
or `backup`). Selection is scoped to that source and is absent
when selection cannot be determined, including when its selector cannot be read.
Candidate data is still verified independently; write and restore checks remain strict. The fixed-name backup from the original
layout can also be inspected. IDs are
opaque file references, not editing-generation tokens or filesystem paths. Unknown
names, links and directories are left untouched and omitted. Each call holds the
root lock. Limits range from 1 through 256; pagination uses ID order, not modification
dates, and `next_cursor` is the last returned ID when more entries remain. Concurrent
file changes across calls require restarting from the first page for a fresh scan.

On macOS, if opening an existing regular lock file for writing is denied, the
store can open it read-only and must still acquire the same exclusive lock.
This does not recreate or modify the lock file or grant permission to write
the store. Contention reports `Busy`, and an unsupported lock fails the operation.

Native candidates verify the record and read its modification time from the same
open file. A legacy read copies the SQLite main/journal/WAL/SHM family into
private temporary files.
SQLite can recover the disposable copy; it never opens or changes the original
family during inspection. Rust checks the 256 MiB raw-family limit before staging
and while copying. The private copy is fingerprinted before SQLite opens it and
checked against the source after inspection. A mismatch fails the inspection.
Payloads retain the configured byte limit. Corruption, foreign ownership and
unsupported formats remain separate errors. `SnapshotCandidateMissing` denotes an absent candidate;
`RawRecoveryLimitExceeded` denotes an excessive raw inspection family. Listing one
bad file never validates it or prevents inspecting other managed candidates.
Rollback journal footers naming a super-journal are refused before SQLite opens
a legacy snapshot, including malformed references.
The store uses single-database transactions; these references can name attached
files outside the managed family. Live operations preserve the raw journal evidence. See the
[SQLite rollback-journal format](https://www.sqlite.org/fileformat2.html#the_rollback_journal).

A `SnapshotCandidate` holds the snapshot, the copied main file's original
modification time and the selection observation. Inspection leaves the editing
baseline and retained files in place. A Rust host reviewing a listed candidate
passes its ID, generation and exact modification timestamp to
`prepare_snapshot_candidate_restore`. The store verifies the candidate and binds
its original payload to the current raw selection under the same lease. A changed
generation or timestamp requires a fresh review. The host validates the held
payload, presents the restore decision and passes those same bytes and token to
`restore_snapshot` after approval. An intervening change to the active selection
invalidates the token.

A verified `InitializedSnapshot` carries an opaque nonempty generation, including
when the payload has zero bytes. `load` returns `Snapshot::Initialized` with these
bytes or `Snapshot::Uninitialized`. Verified candidates, checkpoints and restores
always have an initialized snapshot. Recovery identities are opaque and nonempty,
and modification times are finite.

## Portable recovery copies

A recovery copy can contain an accepted in-memory edit even when its primary store
cannot be written. The host supplies the selected file and any protected configuration
path. Hosts retain their complete payload, schema and UI policy.

```rust
use configuration_storage::{Failure, RecoveryDestination, read_recovery_copy};

let limit = 16 * 1024 * 1024;
let destination = RecoveryDestination::resolve(configuration_directory, selected_path, names_alias)?;
// Obtain approval for replacement before calling write_copy.
destination.write_copy::<Failure>(accepted_draft, limit, || Ok(()))?;
let copy = read_recovery_copy(destination.path(), limit)?;
// Validate copy.payload against the host schema.
let token = store.prepare_restore(&copy.payload)?;
// Present the explicit review. Commit only after approval.
let restored = store.restore_snapshot(&copy.payload, &token)?;
```

Paths must be absolute and contain neither parent components nor embedded NUL
characters. The destination parent must exist. `RecoveryDestination` resolves the
parent and keeps the final file name. It rejects the protected path and any output
inside an existing protected directory, using directory identities on Unix and
Windows to detect filesystem aliases. If the protected path is absent, supply the
`names_alias` hint when the final names may refer to the same entry on the volume.
The admission check compares both the names and the identities of their parents.

Use `create_copy` when the destination must be new. `write_copy` can atomically
replace a selected regular file. Both methods stage private bytes, sync and verify
them, run the caller's precondition, and recheck directory identities before publishing.
Directory spellings ending in a slash or slash-dot are rejected. Reads and writes
reject final symbolic links. On Unix, a named pipe substituted during opening
cannot make the read wait for a writer. Set a limit between 1 byte and 64 MiB for
each recovery copy operation.

The path-only `create_recovery_copy` and `write_recovery_copy` functions are also
available for callers that manage destination protection themselves.

The binary copy format is `NVCSCOPY`, a little-endian UInt32 version (1), a
little-endian UInt64 payload length, a 32-byte SHA-256 digest, then exact payload bytes.
The digest hashes `configuration-storage-recovery-copy-v1` followed by a zero byte,
the preceding 20 header bytes, and the payload. Truncation, trailing bytes, corruption
and excessive lengths are rejected. This checksum proves integrity, not authenticity;
no app identity, license, storage owner or payload schema is inferred from a copy.
`modified_at` records the opened file's modification time.
Dates before the Unix epoch remain valid metadata and retain their negative value.

Restore preparation binds the host-reviewed immutable bytes to the current raw
selection under the store lock without advancing any editing baseline. Commit
the restoration using exactly those bytes and the returned token. A changed payload,
selected write, marker, or selected raw SQLite family fails with `RestoreChanged`.
A damaged current store can be replaced after an explicit review of its raw identity.
Restoration publishes a fresh write generation and retains original generation files;
old writers remain stale. The host must also retain any in-memory edits before changing
its editing session. A source file changing after `read` cannot alter the immutable
payload already reviewed by the host.

`InvalidRecoveryCopy` denotes malformed or corrupt copy bytes.
`UnsupportedRecoveryVersion` reports an unsupported portable copy version.
Copy I/O leaves the primary store untouched. Hosts can cancel before issuing a
synchronous call and must retain the result of a dispatched write.
