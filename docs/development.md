# Development

Run commands from the repository root. Tests use owned temporary stores.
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
storage crate and its recovery tests live in `crates/core/`.

The [SDK workflow](../.github/workflows/check.yml) runs Rust checks on macOS and
Windows x64, and checks Markdown format and local links. Manual runs can
select macOS, Windows or both.

## Independent Rust client

In a clean, committed checkout, prepare the [pinned registry helper's locked
dependencies](https://github.com/naviapps/sdk-tooling/blob/main/docs/REFERENCE.md#git-and-registry-rust-packages)
in the producer Cargo home before running the independent Git dependency check:

```sh
mise run sdk-tooling -- rust-c-consumers --language rust
```

The fixture resolves a fresh Cargo lock at the exact SDK commit and tests
opaque bytes, generation conflicts and backup rotation in the default build.
The check exercises local Git delivery and uses the public registry for
dependency resolution.

If the checkout is shallow, provide a complete local repository or bundle
containing its exact commit:

```sh
mise run sdk-tooling -- rust-c-consumers --language rust \
  --git-source /absolute/verified/configuration-storage.bundle \
  --evidence /absolute/owned-artifacts/storage-rust-consumer.json
```

Choose an unused evidence path outside the checkout for the report and its
companion lock and metadata. On Windows, install the MSVC C++ tools for x64
and add `--windows-architecture x64` to use that target. Windows ARM64 hosts
need ARM64-hosted MSVC and x64 emulation.

## Maintainer distribution checks

[sdk-tooling.toml](../sdk-tooling.toml) pins SDK Tooling and declares the local
and hosted distribution plans. Run `mise run check-distribution` for the
independent Git client, repository-wide lint on macOS, and locked workspace
tests with `legacy-sqlite` on Windows x64. Use the SDK workflow for the source
checks at the same commit.

The [public SDK Tooling workflow](https://github.com/naviapps/sdk-tooling/actions/workflows/check-sdk-distribution.yml)
runs the Rust distribution plans on macOS and Windows x64. Dispatch it with
the full SDK commit SHA on `main`.

```sh
gh workflow run check-sdk-distribution.yml -R naviapps/sdk-tooling \
  -f sdk=configuration-storage -f "revision=$(git rev-parse HEAD)"
```

## Third-party notices

When distributing a binary built with this crate, retain the
[ConfigurationStorage license](../LICENSE) and the notices from Cargo archives
verified against the application's lockfile. For bundled SQLite, retain the
disclaimer from `libsqlite3-sys/sqlite3/sqlite3.h` alongside that crate's MIT
license. Collect the Rust standard-library notices from the compiler used to
build the binary.
