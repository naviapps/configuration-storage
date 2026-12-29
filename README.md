# ConfigurationStorage

Store opaque configuration bytes in Rust with atomic saves, generation checks and
verified recovery. The application owns encoding, schema validation, editing,
save scheduling and recovery decisions.

## Try it locally

Run the [example](examples/standalone-storage.rs) from the SDK checkout.
It creates a temporary store, saves bytes, rejects a stale edit, restores a
backup and reopens the store.

```sh
cargo run --locked --example standalone-storage
```

Use the [Rust toolchain setup](#rust-toolchain) if needed. To test the SDK in a
new project, follow the [independent client guide](docs/development.md#independent-rust-client).

## Rust dependency

Before the first crates.io release, use a Git dependency pinned to the full
commit SHA of the reviewed, published SDK revision.

```toml
[dependencies]
configuration-storage = { git = "https://github.com/naviapps/configuration-storage.git", rev = "<FULL_PUBLISHED_COMMIT_SHA>" }
```

See the [package manifest](Cargo.toml) for the minimum supported Rust version.

The default build operates on the current native store format. Add
`features = ["legacy-sqlite"]` to that dependency to inspect and migrate legacy
SQLite stores and checkpoints. The feature builds bundled SQLite and requires a
C toolchain for the target. See [storage upgrade](docs/RECOVERY.md#storage-upgrade)
for the Rust and command-line migration paths.

## Open a store

Keep the generation of the bytes the user edits. Pass it back on save to
detect another writer's changes. This example uses a single byte as an
application setting. Only an uninitialized store starts with the default.

```rust
use configuration_storage::{Configuration, ConfigurationStore, Snapshot};
use std::path::PathBuf;

fn toggle(directory: PathBuf) -> Result<(), Box<dyn std::error::Error>> {
    let store = ConfigurationStore::open(Configuration {
        directory,
        owner: "com.example.app".into(),
        maximum_payload_bytes: 4096,
    })?;
    let (generation, enabled) = match store.load()? {
        Snapshot::Uninitialized => (None, false),
        Snapshot::Initialized(snapshot) => {
            let enabled = match snapshot.payload.as_slice() {
                [0] => false,
                [1] => true,
                _ => return Err("invalid setting".into()),
            };
            (Some(snapshot.generation), enabled)
        }
    };
    store.save(generation.as_deref(), &[u8::from(!enabled)])?;
    Ok(())
}
```

Choose an absolute directory without `..` or NUL bytes. The store resolves
parent aliases and rejects symbolic links at the managed root and its files.
`store.configuration()` returns the resolved directory. Use a stable owner ID
of 1 to 1,024 ASCII letters, digits, dots, underscores or hyphens. Set the
payload limit between 1 byte and `MAXIMUM_PAYLOAD_BYTES` (64 MiB).

`open` claims an empty directory or opens a matching store. For tools that
must leave absent stores alone, use `ConfigurationStore::open_existing`. It
requires the root, matching owner marker and lock. An absent root returns
`StoreMissing`. A missing or foreign marker returns `OwnerMismatch`.

## Explicit writes

Use `None` only for the first save. Even an empty payload counts as initialized.
Validate defaults and stored bytes before editing. On a load error, preserve
the store and follow [backup and recovery](docs/RECOVERY.md).

Keep the generation returned by a successful save. Saving identical bytes
leaves it unchanged. If you get `Conflict`, keep the draft and reconcile it
with the newly loaded state. A background read never advances a draft's baseline.
`load_if_changed(&known_generation)` returns `None` for a verified match or the
verified snapshot from that read, including `Some(Snapshot::Uninitialized)`.

Use `save_generation` to get just the committed generation. With
`save_generation_checked`, the final precondition runs under the store lease before
writing. Its error must implement `From<configuration_storage::Failure>`.
Do not reenter the store from this check. Concurrent calls can return `Busy`.

Cancel before dispatch when possible. Always collect the result of a dispatched
write because it may commit after cancellation.

## Recovery and development

See [backup and recovery](docs/RECOVERY.md) for checkpoints, restore and the
`configuration-storage-migrate` command. The [development guide](docs/development.md)
covers source checks and packaging.

## Rust toolchain

Install [rustup](https://rust-lang.org/tools/install/) and a native linker.
On Windows, follow the [MSVC setup guide](https://rust-lang.github.io/rustup/installation/windows-msvc.html)
for the C++ Build Tools and Windows SDK. Use `rustup show active-toolchain` in the
checkout to verify the [pin](rust-toolchain.toml). If another tool manager supplies
Cargo, put the rustup bin directory first on `PATH` (`$CARGO_HOME/bin`, or
`.cargo/bin` under your home directory by default).

## License

This project is available under the [MIT License](LICENSE). See the
[third-party notices guidance](docs/development.md#third-party-notices) when
distributing binaries.
