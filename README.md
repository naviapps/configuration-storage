# ConfigurationStorage

Opaque, transactional configuration snapshots for Rust and C. The store
uses bundled SQLite. The C interface is synchronous and uses native ABI 15.

- [Install for Rust or C](#install-from-rust-or-c).
- [Open and write a store](#explicit-writes).
- [Backup and recovery](docs/RECOVERY.md) covers checkpoint review, retained
  snapshots and portable copies.
- [Development](docs/development.md) covers builds and acceptance.

Clients using the SwiftPM Git dependency or the .NET library can keep using
published revision `8f4b275196f2de390c000b8505320cc710726bd9`. See its
[SwiftPM guide](https://github.com/naviapps/configuration-storage/blob/8f4b275196f2de390c000b8505320cc710726bd9/README.md#install-with-swift-package-manager)
and [.NET guide](https://github.com/naviapps/configuration-storage/blob/8f4b275196f2de390c000b8505320cc710726bd9/bindings/dotnet/README.md#install).

## Install from Rust or C

A Rust package can depend on the public storage crate at a reviewed Git
revision. Replace `<FULL_PUBLISHED_COMMIT_SHA>` with its full commit SHA.

```toml
[dependencies]
configuration-storage = { git = "https://github.com/naviapps/configuration-storage.git", rev = "<FULL_PUBLISHED_COMMIT_SHA>" }
```

The Rust crate builds bundled SQLite and needs a C toolchain for its target.

For a macOS C client, run `mise exec -- make prepare-native` in the SDK checkout.
Copy `CConfigurationStorage.framework` from the universal slice of
`Artifacts/CConfigurationStorage.xcframework` with its retained notices.
Include `<CConfigurationStorage/configuration_storage.h>` and link
`-framework CConfigurationStorage` with `-F` and a runtime search path pointing to
the installed framework's parent directory. The C client does not need Rust or
the SDK source checkout. Public C types use the full `ConfigurationStorage` prefix,
including `ConfigurationStorageStore` and `ConfigurationStorageResultView`.
For Windows x64, use the matching DLL, import library and C header from the
[Windows C build](docs/development.md#windows-x64-c-build-and-acceptance).

Compare `configuration_storage_abi_version()` with the header version before opening a
store. ABI 15 uses `configuration_storage_store_request` and
`configuration_storage_recovery_copy_request` for UTF-8 JSON metadata up to 1 MiB
and separate payload bytes. Supply `NULL, 0` for commands without input bytes. For writes,
zero bytes represent an initialized empty payload. The borrowed result view
`configuration_storage_result_view_v14` uses a null payload pointer for absent bytes
and a non-null pointer with length zero for empty bytes. Copy retained data before
destroying its result owner. Update the C header, library and bindings together.
Use `saveGeneration` with the same inputs as `save` to receive only the committed
generation as a JSON string. ABI 15 removes the client save queue. Schedule and
coalesce saves in the host.

## Responsibility

The engine owns files, transactions, generation conflicts, integrity checks,
logical backups and non-destructive restore. C requests pass opaque payload
bytes separately from JSON metadata. Hosts own payload schemas, migration,
editing baselines, save timing, conflict resolution and recovery decisions.

## Explicit writes

```rust
use configuration_storage::{Configuration, ConfigurationStore};

let store = ConfigurationStore::open(Configuration {
    directory: storage_directory,
    owner: "com.example.application".into(),
    maximum_payload_bytes: 16 * 1024 * 1024,
})?;
let editing_base = store.load()?;
// The host validates editing_base.payload and produces encoded_draft.
let saved = store.save(editing_base.generation.as_deref(), &encoded_draft)?;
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
Use `ConfigurationStore::open_existing` or the C equivalent
`configuration_storage_store_open_existing` to require an existing owned root.
Existing-only admission checks ownership and locking without creating either
the root or the lock. Snapshot validation happens during subsequent operations.
An absent root reports `StoreMissing`; an unclaimed or foreign root reports
`OwnerMismatch`.

An uninitialized `Snapshot` has `None` for both `generation` and `payload`.
An initialized empty payload has a generation and `Some(Vec::new())`. Keep
the generation associated with the snapshot being edited and pass it unchanged
to `save`. Use `None` only to initialize a store. A stale generation reports
`Conflict`. Observing a later `load` leaves the host's editing baseline
unchanged. The opaque generation binds the stored write UUID, owner and
verified payload digest. Saving identical bytes with the current generation
retains it.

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

## Independent clients

The [Rust client](fixtures/consumers/rust/src/main.rs) checks opaque bytes,
generation conflicts and backup rotation. The [C client](fixtures/consumers/c/main.c)
checks the installed framework, generation conflicts and bounded restore.

## License

This project is available under the [MIT License](LICENSE). Native builds include
third-party notices from the locked Cargo archives, the retained
[Rust notices](ThirdParty/Rust) and the pinned compiler's standard-library notice.
