# Development

Run commands from the repository root. The tests use owned temporary stores.
For SDK installation and explicit writes, see the [overview](../README.md).

## Setup and source layout

For Rust source checks, use the [pinned Rust toolchain](../rust-toolchain.toml)
and a C compiler for bundled SQLite. Run `cargo fetch --locked` before the
offline checks.

Native C checks use macOS 26 or later, Xcode, Git and mise 2026.10.15 or later.
Set `DEVELOPER_DIR` to the selected Xcode's `Contents/Developer` directory when
using another installation. Review [mise.toml](../mise.toml) before installing
the pinned native tools.

```sh
mise trust mise.toml
mise install
mise exec -- rustup target add aarch64-apple-darwin x86_64-apple-darwin
mise exec -- cargo fetch --locked
```

The Rust fetch prepares locked dependencies for offline checks and the native
framework build. The shared commands fetch the public SDK Tooling revision in
[sdk-tooling.toml](../sdk-tooling.toml) on first use.

`mise exec -- make prepare-native` reuses a verified framework or builds it
into the ignored `Artifacts/` directory. C verification prepares the framework
before running.

Rust crates live in `crates/`. The C ABI fixture is in `crates/ffi/tests/c/`,
and independent Rust and C clients are in `fixtures/consumers/`.

## First test

Run `make check` for Rust formatting, Clippy and the locked, offline test suite.
Use `mise exec -- make check-bindings` for repository-wide lint and the C ABI
fixture against the native framework.

## Choose a check

`make help` lists the available targets; the default `make` runs `make check`.
Run native and distribution targets through `mise exec --` so their recipes
use the pinned tools.

| Command                         | Coverage                                                                      | Executes tests |
| ------------------------------- | ----------------------------------------------------------------------------- | -------------- |
| `make check`                    | Rust formatting, Clippy and tests                                             | Yes            |
| `make check-bindings`           | Repository-wide lint and the C ABI fixture                                    | Yes            |
| `make check-distribution`       | Rust, native and independent Rust and C client checks                         | Yes            |
| `make lint`                     | Owned source formatting, lint and workflow checks                             | No             |
| `make lint-rust`                | Rust workspace Clippy, locked/offline                                         | No             |
| `make prepare-native`           | Reuse a verified macOS framework or build it from the local source            | No             |
| `make native-verify`            | Source/artifact receipt, notices, exports and platform verification           | No             |
| `make check-rust`               | Rust workspace library and test compilation, locked/offline                   | No             |
| `make check-fast`               | Rust formatting and compilation                                               | No             |
| `make test-rust`                | Rust workspace tests and doctests, locked/offline                             | Yes            |
| `make test-c`                   | Native verification and disposable-store C ABI consumer                       | Yes            |
| `make test-installed-consumers` | Independent Git Rust and installed C clients using fresh consumer directories | Yes            |
| `make acceptance`               | Alias for `check-distribution`                                                | Yes            |
| `make clean`                    | Remove checkout-local build outputs                                           | No             |

Use compilation checks while editing and run the relevant tests before handoff.
`make acceptance` runs the full local macOS gate against the source-matched
framework, using the tools and workspace dependencies from [setup](#setup-and-source-layout).
See [independent consumers](#independent-consumers-and-ci) for the fresh Rust cache
and [distribution checks](#maintainer-distribution-checks) for Windows and CI.
The Rust suites exercise storage and recovery behavior. The C fixture
exercises ownership, opaque bytes, typed errors and recovery across the C ABI.

`mise exec -- make format` formats owned source. Static checks select files
with Git and exclude native artifacts and original notices.

`CARGO` accepts an executable path. Use command-scoped `PATH`, `RUSTFLAGS`
and `DEVELOPER_DIR` for provisioned tools. A task can use `CARGO_TARGET_DIR`
for its own Rust build directory. Native builds use `target/native`.

## Independent consumers and CI

Run `make test-installed-consumers` from a clean, committed macOS checkout
to run the independent Git Rust and installed C fixtures.
Both check opaque bytes and generation conflicts in temporary stores. The Rust
fixture resolves a fresh lock at the exact SDK commit and uses the registry to
populate its cache. The C fixture uses a copied framework and notices.
These local gates establish source/artifact consumption, separately from remote
Git authentication or publication.

If your checkout is shallow, run the driver with a complete local repository or
bundle containing its exact commit:

```sh
mise run sdk-tooling -- rust-c-consumers \
  --git-source /absolute/verified/configuration-storage.bundle \
  --evidence /absolute/owned-artifacts/storage-installed-consumers.json
```

Choose an unused evidence path outside the checkout for the report and its
companion lock and metadata files. The report ties the checked-out SDK commit to
the isolated Rust and C fixture results.

The [SDK workflow](../.github/workflows/check.yml) prepares the native
framework and runs the source and C checks on macOS. Windows x64 runs the
Rust checks. Documentation-only changes run Markdown formatting and local
link checks. Manual runs can select macOS, Windows or both.

## Maintainer distribution checks

In [sdk-tooling.toml](../sdk-tooling.toml), `[tooling]` pins the CLI, `[checks]`
describes the clients and `[distribution]` declares the release checks.
The [public SDK Tooling workflow](https://github.com/naviapps/sdk-tooling/actions/workflows/check-sdk-distribution.yml)
builds the macOS framework and runs the C ABI and independent Rust and C
clients. The Windows distribution check builds and verifies the x64 DLL.
Dispatch the workflow with the full SDK commit SHA on `main`.

```sh
gh workflow run check-sdk-distribution.yml -R naviapps/sdk-tooling \
  -f sdk=configuration-storage -f "revision=$(git rev-parse HEAD)"
```

The corresponding local macOS gate is `mise exec -- make check-distribution`.
It prepares the native framework from the checkout before exercising its C
interface and independent clients.

### Windows x64 C build and acceptance

Use a clean checkout in an owned Windows 11 environment with mise and the
host-native version from [rust-toolchain.toml](../rust-toolchain.toml). Install
the Visual Studio C++ tools for the x64 target. On Windows ARM64, use
ARM64-hosted MSVC and Windows x64 emulation.

Review [mise.toml](../mise.toml) and run these commands from the SDK checkout.

```powershell
mise trust mise.toml
mise install python uv cargo:cbindgen
mise exec -- rustup target add x86_64-pc-windows-msvc
mise exec -- cargo fetch --locked --target x86_64-pc-windows-msvc
mise run sdk-tooling -- windows accept
```

SDK Tooling builds the x64 DLL and bundled SQLite with the static CRT, verifies
the native ABI and notices, and runs the Rust workspace and both C fixtures.
The accepted native build is retained in `.native-build/windows/win-x64`.
Use its DLL and MSVC import library with the generated
`crates/ffi/include/configuration_storage.h` from the same build.

## Native rebuilds and provenance

`mise exec -- make native` regenerates the C header and module map from the
Rust FFI declarations before building the framework. Git ignores those local
outputs. Source checks compare the generated files with the copies bundled in
the XCFramework.

The `[native]` section of [sdk-tooling.toml](../sdk-tooling.toml) declares the
framework inputs, symbol prefix and minimum macOS version. The `make native`
target requires the pinned Rust toolchain and both Darwin standard-library
targets. Run `mise exec -- cargo fetch --locked` before the rebuild to prepare
all target dependencies. It builds `libconfiguration_storage.dylib` in
`target/native` and bundles both slices with minimum macOS 26.0. Its receipt is
`Artifacts/native-build.json`; verification never refreshes it.

An ABI change requires matching native frameworks, Windows x64 DLLs, headers
and receipts. Run the C ABI and independent consumer checks before advancing
pins.

Native builds collect production and build notices for arm64/x86_64 macOS and
Windows x64 from Cargo archives verified against `Cargo.lock`. This includes the
bundled SQLite disclaimer from `libsqlite3-sys/sqlite3/sqlite3.h` alongside the
crate's MIT license. Builds assemble the Rust notices from retained text files and
`COPYRIGHT-library.html` from the pinned compiler. The
[provenance](../ThirdParty/Rust/provenance.json) supplies the expected hashes.
Frameworks include the notices in `Resources/ThirdPartyNotices.txt`. Windows
builds include the original notice files and their registry inventory.
