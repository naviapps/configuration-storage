# Development

Run the repository checks from the repository root. Tests use owned temporary stores.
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

`mise run check` and `mise run check-source` run formatting, Clippy and offline
tests in both the default and `legacy-sqlite` builds. For a faster check while
editing, run `cargo check --workspace --all-targets --locked --offline`. The
storage crate is at the repository root, with source in `src/` and
integration tests in `tests/`.

Run `mise run check-quality` to check unused Rust dependencies and GitHub Actions
workflows. The task installs its pinned lint tools when needed.

The [SDK workflow](../.github/workflows/check.yml) runs Rust checks on macOS and
Windows x64, and checks local Markdown links. Manual runs can
select macOS, Windows or both.

The local and installed command checks use the same CLI fixture. It upgrades a
legacy SQLite primary and checkpoint, verifies the original files are preserved,
and exports both exact payloads by the newly selected candidate IDs. A second
export verifies that an existing destination is preserved. Run this check against
the CLI built from the local checkout.

```sh
cargo test --locked --offline --features legacy-sqlite --test migration_cli
```

## Independent Rust client

Create a directory outside the SDK checkout and any Cargo workspace.

```sh
mkdir storage-example
cd storage-example
```

Follow the [Rust toolchain setup](../README.md#rust-toolchain).

Before initializing the binary project, save this `rust-toolchain.toml` in the
client directory. Copy the `channel` from the
[SDK toolchain file](../rust-toolchain.toml) at the revision you are using.

```toml
[toolchain]
channel = "<SDK_RUST_VERSION>"
profile = "minimal"
```

Initialize the client project in the same terminal.

```text
cargo init --edition 2024
```

Add [the default Git dependency](../README.md#rust-dependency) to `Cargo.toml`.
Save the [client fixture](../fixtures/consumers/rust/src/main.rs) from the same
published revision as `src/main.rs`.

Create an empty fixture directory and pass its absolute path. Use a fresh
directory for each run. The client leaves a `store` subdirectory there.

```sh
cargo run -- /absolute/path/to/empty-fixture-directory
```

In Windows PowerShell, create and pass a fresh temporary directory.

```powershell
$fixtureDirectory = Join-Path ([IO.Path]::GetTempPath()) ([Guid]::NewGuid().ToString())
New-Item -ItemType Directory -Path $fixtureDirectory | Out-Null
cargo run -- $fixtureDirectory
```

The client saves and checkpoints opaque bytes, then makes a later edit through
a second store handle. The first handle detects the newer snapshot and rejects
a save based on the old generation. The client restores the checkpoint by ID
and reopens the store to verify the restored bytes in the default build.

### Legacy SQLite

Repeat the client setup in a fresh directory outside the SDK checkout and any
Cargo workspace. Use the same published revision and `src/main.rs` fixture. Add
`features = ["legacy-sqlite"]` to the [Git dependency](../README.md#rust-dependency)
and run the client with a fresh fixture directory. The client verifies the same
native store operations with bundled SQLite enabled.

The [storage upgrade guide](RECOVERY.md#storage-upgrade) shows how to install
`configuration-storage-migrate` from the same revision, upgrade a legacy store,
list its candidates and export a recovery copy. The
[maintainer distribution checks](#maintainer-distribution-checks) run the
[shared migration fixture](../fixtures/consumers/rust/migration_export.rs) with
the installed command.

### Maintainer evidence

From a clean, committed checkout, run the independent Git dependency check:

```sh
mise run sdk-tooling -- rust-consumers
```

The client resolves the exact SDK commit through a local Git mirror and fetches
dependencies from crates.io into a fresh Cargo home. It then builds the fixture
offline using the resulting lockfile. It runs the fixture with the default
dependency and with `legacy-sqlite` enabled. The default graph excludes SQLite,
and the legacy build requires the bundled SQLite feature and a C compiler.

If the checkout is shallow, provide a complete local repository or bundle
containing its exact commit:

```sh
mise run sdk-tooling -- rust-consumers \
  --git-source /absolute/verified/configuration-storage.bundle \
  --evidence /absolute/owned-artifacts/storage-rust-consumer.json
```

Choose an unused evidence path outside the checkout for the report and its
companion lock and metadata. On Windows, install the MSVC C++ tools for x64
and add `--windows-architecture x64` to use that target. Windows ARM64 hosts
need ARM64-hosted MSVC and x64 emulation.

## Maintainer distribution checks

[sdk-tooling.toml](../sdk-tooling.toml) pins Rust SDK Tooling and declares the local
and hosted distribution plans. Run `mise run check-distribution` for the
independent Git client on both platforms, unused dependencies and workflow
checks on macOS, and locked workspace tests with `legacy-sqlite` on Windows x64.
On both platforms, the plan builds the fixture driver in the workspace target
directory. The driver installs `configuration-storage-migrate` from the exact
published Git revision with its own fresh Cargo home, build and install
directories, then runs the shared CLI fixture. Run the full plan at a published
commit.
Use the SDK workflow for Rust formatting and the other source checks at the
same commit.

The [public Rust SDK Tooling workflow](https://github.com/naviapps/rust-sdk-tooling/actions/workflows/check-sdk-distribution.yml)
runs the Rust distribution plans on macOS and Windows x64. Dispatch it with
the full SDK commit SHA on `main`.

```sh
gh workflow run check-sdk-distribution.yml -R naviapps/rust-sdk-tooling \
  -f sdk=configuration-storage -f "revision=$(git rev-parse HEAD)"
```

## Third-party notices

When distributing a binary built with this crate, retain the
[ConfigurationStorage license](../LICENSE) and the notices from Cargo archives
verified against the application's lockfile. For bundled SQLite, retain the
disclaimer from `libsqlite3-sys/sqlite3/sqlite3.h` alongside that crate's MIT
license. Collect the Rust standard-library notices from the compiler used to
build the binary.
