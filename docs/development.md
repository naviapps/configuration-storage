# Development

Run the repository checks from the root of a Git checkout of the SDK. Tests use owned temporary stores.
For installation and explicit writes, see the [overview](../README.md).

## Setup and checks

Use the [pinned Rust toolchain](../rust-toolchain.toml). The legacy migration
tests also need a C compiler for bundled SQLite. Review [mise.toml](../mise.toml)
before installing its tools.

```sh
mise trust mise.toml
mise install
mise exec -- cargo fetch --locked
mise run check
```

`mise run check` runs the source and quality checks. Use `mise run check-source` for Rust
formatting, Clippy and offline tests in both the default and `legacy-sqlite` builds. For a faster
check while editing, run `cargo check --workspace --all-targets --locked --offline`. The
storage crate is at the repository root, with source in `src/` and integration tests in `tests/`.

Run `mise run check-quality` separately to check document and configuration formatting, unused Rust
dependencies and workflow correctness. The task installs its pinned tools when needed. Use
`mise run format` to apply dprint and Rust formatting.

The [repository workflow](../.github/workflows/check.yml) runs `check-quality` and
Rust workspace tests at the declared minimum Rust version on Ubuntu, `check-source`
on macOS 27, and x64 Rust workspace tests on Windows. Tests run in both feature
configurations. Push and pull request checks also verify Markdown links. A manual
source check includes the Ubuntu checks when selecting all platforms.
Select the `distribution` operation to run the package and installation checks
on macOS or Windows.

The local and installed command checks use the same CLI fixture. It upgrades a
legacy SQLite primary and checkpoint, verifies the original files are preserved,
and exports both exact payloads by the newly selected candidate IDs. A second
export verifies that an existing destination is preserved. Run this check against
the CLI built from the local checkout.

```sh
cargo test --locked --offline --features legacy-sqlite --test migration_cli
```

## Standalone Rust example

Run the [storage example](../examples/standalone-storage.rs) in both feature modes:

```sh
cargo run --locked --offline --example standalone-storage
cargo run --locked --offline --features legacy-sqlite --example standalone-storage
```

The example starts with an empty temporary directory, saves and checkpoints opaque bytes,
then makes a later edit through a second store handle. The first handle detects the newer
snapshot and rejects a save based on the old generation. It restores the checkpoint by ID
and reopens the store to verify the restored bytes.

The default build omits SQLite. The `legacy-sqlite` example exercises the same native API
with bundled SQLite enabled. The dependency graph test checks that the default Cargo graph
excludes `rusqlite` and `libsqlite3-sys`, and that both use their `bundled` feature in the
legacy graph. To inspect the resolved dependencies, run `cargo tree --locked`
with or without `--features legacy-sqlite`.

## Independent Rust client

Create a fresh project outside the SDK checkout and any other Cargo workspace. Follow
the [Rust toolchain setup](../README.md#rust-toolchain) and use Rust 1.99.1 or newer.

```sh
cargo new --edition 2024 storage-example
cd storage-example
```

Replace `<FULL_PUBLISHED_COMMIT_SHA>` with the reviewed SDK commit and copy the
[storage example](../examples/standalone-storage.rs) from that same revision to `src/main.rs`.
Install a C toolchain for the second run, which builds bundled SQLite.

```sh
cargo add configuration-storage --git https://github.com/naviapps/configuration-storage.git --rev '<FULL_PUBLISHED_COMMIT_SHA>'
cargo add tempfile@3
cargo run --locked
cargo run --locked --features configuration-storage/legacy-sqlite
```

The example owns its temporary store and checks saves, conflicts and recovery.
Keep the resulting lockfile for reproducible client builds.
The [storage upgrade guide](RECOVERY.md#storage-upgrade)
shows how to install the migration command from the matching SDK revision. After publication,
repeat with the corresponding registry dependency.

## Cargo package checks

Run the package and install checks on macOS and Windows using a native C toolchain for
bundled SQLite. Windows ARM64 hosts can also use ARM64-hosted MSVC and x64 emulation.

```sh
mise run check-package
```

Cargo creates and verifies the crate archive with both feature sets. The task runs the
storage example in both modes and uses `cargo install --path .` with `legacy-sqlite` to
install the migration command into a temporary directory. The installed executable runs
the [same CLI fixture](../tests/fixtures/migration_export.rs) as the source tests.

The package checks permit uncommitted files for local development. Before release, repeat
`mise run check` and `mise run check-package` from the clean checkout to be published.
Check the package contents with `cargo package --locked --list`. Once registry publishing
is configured, publish with `cargo publish --locked`, then use the published crates.io
version in consumer manifests and lockfiles. The [storage upgrade guide](RECOVERY.md#storage-upgrade)
describes installing the migration command for an application using that released version.

## Third-party notices

When distributing a binary built with this crate, retain the
[ConfigurationStorage license](../LICENSE) and the notices from Cargo archives
verified against the application's lockfile using
[Cargo License Notices](https://github.com/naviapps/cargo-license-notices).
For bundled SQLite, retain the
disclaimer from `libsqlite3-sys/sqlite3/sqlite3.h` alongside that crate's MIT
license. Collect the Rust standard-library notices from the compiler used to
build the binary.
