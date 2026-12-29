# ConfigurationStorage

Store opaque configuration bytes in Rust with atomic saves, generation checks and
verified recovery. The application owns encoding, schema validation, editing,
save scheduling and recovery decisions.

- [Install the Rust crate](#rust-dependency).
- [Verify the installation with an independent Rust client](docs/development.md#independent-rust-client).
- [Open a store](#open-a-store) and [save an edit](#explicit-writes).
- [Back up, recover or upgrade a store](docs/RECOVERY.md). The guide includes the
  `configuration-storage-migrate` command.
- [Develop and verify the SDK](docs/development.md).

## Rust dependency

Before the first crates.io release, use a Git dependency pinned to the full
commit SHA of the reviewed, published SDK revision.

```toml
[dependencies]
configuration-storage = { git = "https://github.com/naviapps/configuration-storage.git", rev = "<FULL_PUBLISHED_COMMIT_SHA>" }
```

Once version 0.1.0 is published, use `configuration-storage = "0.1"` to depend
on the registry release. The [package manifest](Cargo.toml) declares the
minimum supported Rust version (1.99.1).

The default build operates on the current native store format. Add
`features = ["legacy-sqlite"]` to that dependency to inspect and migrate legacy
SQLite stores and checkpoints. The feature builds bundled SQLite and requires a
C toolchain for the target. See [storage upgrade](docs/RECOVERY.md#storage-upgrade)
for the Rust and command-line migration paths.

## Rust toolchain

Install rustup and a native linker for your target. On Windows with the MSVC
toolchain, install the Microsoft C++ Build Tools and Windows SDK. Put rustup's
Cargo bin directory first on `PATH` in the terminal you use for the examples.

Use this command on macOS or Linux.

```sh
export PATH="${CARGO_HOME:-$HOME/.cargo}/bin:$PATH"
```

Use these commands in Windows PowerShell.

```powershell
$cargoHome = if ($env:CARGO_HOME) { $env:CARGO_HOME } else { Join-Path $HOME '.cargo' }
$cargoBin = Join-Path $cargoHome 'bin'
$env:PATH = "$cargoBin$([IO.Path]::PathSeparator)$env:PATH"
```

## Open a store

```rust
use configuration_storage::{Configuration, ConfigurationStore};

let store = ConfigurationStore::open(Configuration {
    directory: storage_directory,
    owner: "com.example.app".into(),
    maximum_payload_bytes: 16 * 1024 * 1024,
})?;
```

Use an absolute directory path without parent components or embedded NUL bytes.
Use a stable owner ID of 1 through 1,024 bytes containing ASCII letters, digits
or `.`, `_` and `-`. Set a payload limit of 1 through
`MAXIMUM_PAYLOAD_BYTES` (64 MiB). Parent aliases are resolved on open and
`store.configuration()` returns the effective configuration, including the
resolved directory. The managed root and its files reject symbolic links.

`open` opens a matching store or claims an empty root. Use
`ConfigurationStore::open_existing` for tools that should require an existing
owned store. It checks ownership and locking without creating directories,
the owner marker or the lock. `StoreMissing` means that the root was absent
during existing-only admission. A missing or foreign owner reports
`OwnerMismatch`. Later operations require the existing lock, recheck
ownership and verify the relevant snapshot data.

## Explicit writes

Keep the generation of the exact snapshot the user edits. Validate stored bytes
with the application's decoder before producing a draft, and validate defaults
before the first save. The example uses application-supplied defaults and
validation/editing functions.

```rust
use configuration_storage::Snapshot;

let editing_base = match store.load()? {
    Snapshot::Initialized(snapshot) => {
        validate_payload(&snapshot.payload)?;
        snapshot
    }
    Snapshot::Uninitialized => {
        validate_payload(initial_payload)?;
        store.save(None, initial_payload)?
    }
};
let encoded_draft = edit_and_encode(&editing_base.payload)?;
let saved = store.save(Some(&editing_base.generation), &encoded_draft)?;
```

An empty payload still yields `Initialized`. Use `None` as the expected
generation only for the first save. If `load` reports a missing selection,
corruption, a foreign owner or an unsupported format, preserve the data and
follow [backup and recovery](docs/RECOVERY.md). Initialization also checks for
retained data and competing first writes before publishing.

A stale editing generation reports `Conflict`. Preserve the draft and resolve
the conflict against the newly loaded state before trying another save. A
background `load` or `load_if_changed` does not update the generation associated
with an existing draft. `load_if_changed(&known_generation)` returns `None` only
after verifying a match. A changed state returns the verified snapshot from the
same read, including `Some(Snapshot::Uninitialized)` for an uninitialized store.
Saving identical bytes against the current generation keeps that generation.

Use the returned generation as the new editing baseline after a successful save.
When the application already owns the encoded draft, use `save_generation` to
return only the committed generation. Use `save_generation_checked` if the
application needs to recheck a precondition while the store lease is held.

```rust
let generation = store.save_generation_checked(
    Some(&editing_base.generation),
    &encoded_draft,
    check_edit_session,
)?;
```

The check runs before writing and returns the application's error on rejection.
Its error type must implement `From<configuration_storage::Failure>`. Avoid
reentering this store from the check. The lease coordinates clients using this
store. Concurrent operations can return `Busy`. The host can cancel before
dispatching a synchronous call and must keep the result of every dispatched
write, including a commit that succeeds after cancellation was requested.

## License

This project is available under the [MIT License](LICENSE). See the
[third-party notices guidance](docs/development.md#third-party-notices) when
distributing binaries.
