# Development

Run commands from the repository root. The tests use owned temporary stores.
For SDK installation and explicit writes, see the [overview](../README.md).

## Setup and source layout

Use macOS 26 or later, full Xcode with Swift 6.3 or newer, Git and mise
2026.10.15 or later. Set `DEVELOPER_DIR` to the selected Xcode's
`Contents/Developer` directory when using another installation.
Review [mise.toml](../mise.toml) and [rust-toolchain.toml](../rust-toolchain.toml)
before installing the pinned tools.

```sh
mise trust mise.toml
mise install
mise exec -- rustup target add aarch64-apple-darwin x86_64-apple-darwin
mise exec -- cargo fetch --locked
```

The Rust fetch prepares locked dependencies for offline checks and the native
framework build. The shared commands fetch the public SDK Tooling revision in
[sdk-tooling.toml](../sdk-tooling.toml) on first use.

Before opening a consuming SwiftPM or Xcode project, run
`mise exec -- make prepare-native` in the SDK checkout. It verifies and reuses
an existing framework or builds it from the local source into the ignored
`Artifacts/` directory.

Swift sources and tests live in `Sources/` and `Tests/`. Rust crates live in
`crates/`, with C ABI tests under `crates/ffi/tests/c/`. Independent clients
live in `fixtures/consumers/`.

## First test

Run `mise exec -- make test` for the Swift tests after setup. The target
prepares the native framework automatically. Run `mise exec -- make check`
for the full source check, including the C ABI and standalone SwiftPM client.

## Choose a check

`make help` lists the available targets; the default `make` runs `make check`.
Run Make targets through `mise exec --` so their recipes use the pinned tools.

| Command                         | Coverage                                                                                   | Executes tests |
| ------------------------------- | ------------------------------------------------------------------------------------------ | -------------- |
| `make check`                    | Source lint, Rust Clippy and tests, C ABI, Swift tests and the standalone SwiftPM consumer | Yes            |
| `make check-distribution`       | Distribution fixture tests, C ABI and independent Rust and C clients                       | Yes            |
| `make lint`                     | Owned source formatting, lint and workflow checks                                          | No             |
| `make lint-rust`                | Rust workspace Clippy, locked/offline                                                      | No             |
| `make prepare-native`           | Reuse a verified macOS framework or build it from the local source                         | No             |
| `make native-verify`            | Source/artifact receipt, notices, exports and platform verification                        | No             |
| `make check-rust`               | Rust workspace library and test compilation, locked/offline                                | No             |
| `make check-swift`              | Strict Swift library and test compilation against the generated framework                  | No             |
| `make check-fast`               | Owned source lint and both Rust/Swift compilation checks                                   | No             |
| `make test-rust`                | Rust workspace tests and doctests, locked/offline                                          | Yes            |
| `make test`                     | Strict Swift tests against the generated framework                                         | Yes            |
| `make test-consumer`            | Standalone SwiftPM public-API consumer                                                     | Yes            |
| `make test-c`                   | Native verification and disposable-store C ABI consumer                                    | Yes            |
| `make test-distribution-tools`  | SDK build/fixture policy tests                                                             | Yes            |
| `make test-installed-consumers` | Independent Git Rust and installed C clients using fresh consumer directories              | Yes            |
| `make acceptance`               | `check` and `check-distribution`                                                           | Yes            |
| `make clean`                    | Remove checkout-local build outputs                                                        | No             |

Use compilation checks while editing and run the relevant tests before handoff.
`make acceptance` runs the full local macOS gate against the source-matched
framework, using the tools and workspace dependencies from [setup](#setup-and-source-layout).
See [independent consumers](#independent-consumers-and-ci) for the fresh Rust cache
and [distribution checks](#maintainer-distribution-checks) for Windows and CI.
Swift and C build and test targets prepare the native framework before using it.

The Rust suites own storage and recovery behavior. The C and Swift suites
exercise it through their respective interfaces and verify how they handle
ownership, opaque bytes and typed failures.

`mise exec -- make format` formats owned source. Static checks select files with
Git and exclude native artifacts and original notices. Swift tests use complete
concurrency checks and warnings as errors against UUID-owned temporary stores.

`CARGO` and `SWIFT` accept executable paths. Use command-scoped `PATH`,
`RUSTFLAGS` and `DEVELOPER_DIR` for provisioned tools. Keep the pinned Rust
toolchain on `PATH` for Cargo and the native builder. Reuse `target/` and
`.build/` between edits, or use `CARGO_TARGET_DIR` for a task-owned Rust
directory. Native builds use `target/native`.

## Independent consumers and CI

`make test-consumer` runs `fixtures/consumers/swift` against a fresh copy of the
installable SDK, checking opaque-byte round trips and stale-generation rejection
through the public product. Run `make test-installed-consumers` from a clean,
committed macOS checkout to run the independent Rust Git and installed C fixtures.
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

The [SDK workflow](../.github/workflows/check.yml) prepares the native framework,
then runs strict Swift tests and the standalone SwiftPM client on macOS 26 and
27. The source workflow runs Rust checks on macOS and Windows x64.
Documentation-only changes run Markdown formatting and local link checks.
Manual runs can select macOS, Windows or both.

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
mise run sdk-tooling -- python -m distribution.verify_windows
```

The driver builds the x64 DLL and bundled SQLite with the static CRT, verifies
the native ABI and notices, and runs the C ABI and independent C clients.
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

Retain the production and build notices for arm64/x86_64 macOS and Windows x64,
including Windows notices during a macOS rebuild. See the [registry notice inventory](../ThirdParty/registry-notices.json)
for crate versions. Preserve the bundled SQLite disclaimer from
`libsqlite3-sys/sqlite3/sqlite3.h` alongside the crate's MIT license.

Builds use the local Rust notices and their [source and hash provenance](../ThirdParty/Rust/provenance.json).
Frameworks preserve the notices in `Resources/ThirdPartyNotices.txt`.
Windows builds retain the original notice files.
