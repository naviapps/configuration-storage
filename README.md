# ConfigurationStorage

Opaque configuration snapshots for Rust applications, with atomic writes,
generation checks and verified recovery.

- [Add the Rust dependency](#rust-dependency).
- [Open and write a store](#explicit-writes).
- [Backup and recovery](docs/RECOVERY.md) covers checkpoint review, retained
  snapshots and portable copies.
- [Development](docs/development.md) covers source and consumer checks.

## Rust dependency

A Rust package can depend on the public storage crate at a reviewed Git
revision. Replace `<FULL_PUBLISHED_COMMIT_SHA>` with its full commit SHA.

```toml
[dependencies]
configuration-storage = { git = "https://github.com/naviapps/configuration-storage.git", rev = "<FULL_PUBLISHED_COMMIT_SHA>" }
```

The default build reads and writes Rust snapshots without SQLite. Enable the
`legacy-sqlite` Cargo feature in a migration or recovery tool to read old SQLite
stores and checkpoints. To convert an existing store using the standalone
utility, follow [storage upgrade](docs/RECOVERY.md#storage-upgrade). Building the
utility requires a target C toolchain for bundled SQLite.

## Responsibility

The engine owns files, transactions, generation conflicts, integrity checks,
logical backups and non-destructive restore. Hosts own payload schemas,
migration, editing baselines, save timing, conflict resolution and recovery
decisions.

## Explicit writes

```rust
use configuration_storage::{Configuration, ConfigurationStore, Snapshot};

let store = ConfigurationStore::open(Configuration {
    directory: storage_directory,
    owner: "com.example.application".into(),
    maximum_payload_bytes: 16 * 1024 * 1024,
})?;
let editing_base = store.load()?;
let expected_generation = match &editing_base {
    Snapshot::Uninitialized => None,
    Snapshot::Initialized(snapshot) => {
        // The host validates snapshot.payload before editing.
        Some(snapshot.generation.as_str())
    }
};
// The host produces encoded_draft from the editing base.
let saved = store.save(expected_generation, &encoded_draft)?;
```

Call `save_generation` when the host already retains the encoded draft and
only needs the committed generation. It performs the same transaction as
`save`.
Rust callers can use `save_generation_checked` to recheck a host precondition
under the store lease before the transaction. A rejection returns the host's
error and leaves the generation unchanged. The check should avoid recursive
store calls. The lease only coordinates access through this store.

Use an absolute directory path without parent components. The engine resolves
existing parent aliases before creating missing directories and keeps that
resolved root for the lifetime of the handle. The store root, its managed
subdirectories and files reject symbolic links. The payload limit must be 1
byte through 64 MiB. Oversized saves and restores fail before publication.

`ConfigurationStore::open` opens an owned store or claims an empty root.
Use `ConfigurationStore::open_existing` to require an existing owned root.
Existing-only admission checks ownership and locking without creating either
the root or the lock. After either admission path, subsequent operations require
the existing lock and recheck ownership. Snapshot validation happens during
subsequent operations.
An absent root reports `StoreMissing`; an unclaimed or foreign root reports
`OwnerMismatch`.

`load` returns `Snapshot::Uninitialized` or `Snapshot::Initialized` with an
`InitializedSnapshot` containing the generation and payload. An empty payload
is still initialized. Saves, restores, verified backup and recovery candidate
reads return initialized snapshots. Keep the generation associated with the
snapshot being edited and pass it unchanged to `save`. Use `None` only to initialize a store. A stale generation reports
`Conflict`. Observing a later `load` leaves the host's editing baseline
unchanged. The opaque generation binds the stored write UUID, owner and
verified payload digest. Saving identical bytes with the current generation
retains it.

Ordinary saves and checkpoint rotation require native storage. A legacy primary
must be converted before saving. A legacy checkpoint can still be read with
`legacy-sqlite` enabled, and must be migrated or recovered before rotation.
Explicit migration preserves the editing generation. The default build reports
`LegacyMigrationRequired` when opening a legacy store or reviewing a legacy
checkpoint.
See [storage upgrade](docs/RECOVERY.md#storage-upgrade) for file retention
and older-writer behavior.

Unreadable, foreign, missing selected or newer-format data requires an
explicit recovery decision before seeding. Retained generations, backups and
raw recovery evidence also prevent initialization over an apparently empty
selection.

Instances and processes can encounter `Busy` while competing for the store
lock. The host controls scheduling and may cancel before dispatching a
synchronous call. Keep the result of any dispatched write, including a
successful commit after late cancellation.

Use `prepare_backup`, review the held checkpoint or its absence, and pass the
preparation token to `create_backup`. Restore uses a separate token. See the
[recovery guide](docs/RECOVERY.md) for the review and retention rules.

## Independent client

The [Rust client](fixtures/consumers/rust/src/main.rs) checks opaque bytes,
generation conflicts and backup rotation.

## License

This project is available under the [MIT License](LICENSE). See the
[third-party notices guidance](docs/development.md#third-party-notices) for
applications that distribute binaries.
