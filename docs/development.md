# Development

Run commands from the repository root. The tests use owned temporary stores.
For SDK installation and explicit writes, see the [overview](../README.md).

## First test

On macOS 26 or later with full Xcode providing Swift 6.3 or newer, run:

```sh
swift test -Xswiftc -warnings-as-errors
```

These tests use the tracked XCFramework. For another Xcode installation, set
`DEVELOPER_DIR` to its `Contents/Developer` directory for the command.

## Setup and source layout

The full contributor check also uses Git and mise 2026.10.15 or later. Review [mise.toml](../mise.toml)
for Python and static tools, [global.json](../global.json) for .NET, and
[rust-toolchain.toml](../rust-toolchain.toml) for Rust, rustfmt and Clippy.

```sh
mise trust mise.toml
mise install
mise exec -- cargo fetch --locked --target host-tuple
mise exec -- make check
```

The fetch prepares the locked Rust dependencies for offline checks on the host.
Contributor checks use the tracked framework. The shared commands fetch the
public SDK Tooling revision declared in [sdk-tooling.toml](../sdk-tooling.toml)
on first use. SwiftPM and NuGet installation use the distributed SDK.

For a source checkout without a matching framework, prepare the native inputs
before opening a SwiftPM or Xcode project that uses it:

```sh
mise exec -- rustup target add aarch64-apple-darwin x86_64-apple-darwin
mise exec -- cargo fetch --locked
mise exec -- make prepare-native
```

`prepare-native` reuses a verified framework and otherwise builds it through the
pinned SDK Tooling. Run `make check` afterward to validate the source checkout.

Swift sources and tests live in `Sources/` and `Tests/`. See
[Swift usage](../README.md#explicit-writes) for the public API. Rust crates live in
`crates/`, with C ABI tests in `crates/ffi/tests/c/`. .NET projects use
`bindings/dotnet/src/` and `bindings/dotnet/tests/`. Packaging checks are in
`distribution/` and independent consumers are in `fixtures/consumers/`. Cross-language guides are
in `docs/`. Tracked native frameworks and receipts are in `Artifacts/`.

## Choose a check

`make help` lists the available targets; the default `make` runs `make check`.
Run Make targets through `mise exec --` so their recipes use the pinned tools.

| Command                         | Coverage                                                                                                | Executes tests |
| ------------------------------- | ------------------------------------------------------------------------------------------------------- | -------------- |
| `make check`                    | Source lint, Rust Clippy and tests, .NET binding tests, Swift tests and the standalone SwiftPM consumer | Yes            |
| `make check-distribution`       | Distribution fixture tests, native verification, C/.NET/NuGet checks and installed Rust/C clients       | Yes            |
| `make lint`                     | Owned source format/lint, workflow checks and managed whitespace                                        | No             |
| `make lint-rust`                | Rust workspace Clippy, locked/offline                                                                   | No             |
| `make prepare-native`           | Reuse a verified macOS framework or build it from the local source                                      | No             |
| `make native-verify`            | Source/artifact receipt, notices, exports and platform verification                                     | No             |
| `make check-rust`               | Rust workspace library and test compilation, locked/offline                                             | No             |
| `make check-swift`              | Strict Swift library and test compilation against the tracked framework                                 | No             |
| `make check-fast`               | Owned source lint and both Rust/Swift compilation checks                                                | No             |
| `make test-rust`                | Rust workspace tests and doctests, locked/offline                                                       | Yes            |
| `make test-managed`             | .NET binding tests with fake-native responses                                                           | Yes            |
| `make test`                     | Strict Swift tests against the tracked framework                                                        | Yes            |
| `make test-consumer`            | Standalone SwiftPM public-API consumer                                                                  | Yes            |
| `make test-c`                   | Native verification and disposable-store C ABI consumer                                                 | Yes            |
| `make test-native-bindings`     | Native verification and C/.NET tests against the tracked framework                                      | Yes            |
| `make test-bindings`            | Native verification, C/.NET tests and clean local NuGet consumer (.NET 10 required)                     | Yes            |
| `make test-distribution-tools`  | SDK build/fixture policy tests                                                                          | Yes            |
| `make test-installed-consumers` | Independent Git Rust and installed C clients using fresh consumer directories                           | Yes            |
| `make acceptance`               | `check` and `check-distribution`                                                                        | Yes            |
| `make clean`                    | Remove checkout-local build outputs                                                                     | No             |

Use compilation checks while editing and run the relevant tests before handoff.
`make acceptance` runs the full local macOS gate against the source-matched
framework, using the tools and workspace dependencies from [setup](#setup-and-source-layout).
See [independent consumers](#independent-consumers-and-ci) for the fresh Rust cache
and [distribution checks](#maintainer-distribution-checks) for Windows and CI.
Rebuilds and host or device validation are separate operations. One Make
invocation runs the most complete requested binding check and writes one
`build/bindings/acceptance.json` receipt.

The Rust suites own storage and recovery behavior. The C, Swift and .NET suites
exercise it through their respective interfaces and verify how they handle
ownership, opaque bytes and typed failures.

`mise exec -- make format` formats owned source. Static checks select files with
Git and exclude native artifacts and original notices. Swift tests use complete
concurrency checks and warnings as errors against UUID-owned temporary stores.

`CARGO` and `SWIFT` accept executable paths. `DOTNET_BIN` selects .NET for managed
checks and binding fixtures. Use command-scoped `PATH`, `RUSTFLAGS` and
`DEVELOPER_DIR` for provisioned tools. Keep a matching Rust toolchain on `PATH` for Cargo subcommands
and the native builder. Reuse `target/` and `.build/` between edits;
`CARGO_TARGET_DIR` can select a task-owned Rust directory. Native builds use `target/native`.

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

The [SDK workflow](../.github/workflows/check.yml) runs strict Swift tests and
the standalone SwiftPM consumer on macOS 26 and 27. It runs source lint, Rust
checks and .NET binding tests on macOS 27, and Rust and .NET SDK tests on Windows
x64. Documentation-only changes run Markdown formatting and local link checks.
Manual runs can select macOS, Windows or both.

## Maintainer distribution checks

In [sdk-tooling.toml](../sdk-tooling.toml), `[tooling]` pins the CLI, `[checks]`
describes the SDK's fixtures, and `[distribution]` declares the release checks
and NuGet package inputs. The [public SDK Tooling workflow](https://github.com/naviapps/sdk-tooling/actions/workflows/check-sdk-distribution.yml)
verifies the native receipts and standalone Swift, Rust and C consumers. It
packs the verified macOS and Windows native libraries in one NuGet package and
uses the same package bytes for each independent .NET consumer. Dispatch it
with the full commit SHA of the SDK on `main`:

```sh
gh workflow run check-sdk-distribution.yml -R naviapps/sdk-tooling \
  -f sdk=configuration-storage -f "revision=$(git rev-parse HEAD)"
```

The [local distribution check](#choose-a-check) uses the existing framework.
Its macOS source fixture copies the framework executable beside its
managed output using the MSBuild property `ConfigurationStorageNativeLibrary`.
The receipt records the selected .NET SDK's runtime identifier. The C fixture
uses the host C toolchain's default architecture.
The standalone NuGet fixture loads the packaged native asset through .NET with
JSON reflection disabled.

### Windows x64 package acceptance

Use an owned Windows 11 environment with mise and the host-native Rust version
in [`rust-toolchain.toml`](../rust-toolchain.toml). Install the
`x86_64-pc-windows-msvc` standard library, fetch locked Cargo dependencies and
prepare Visual Studio C++ tools for the x64 target. An ARM64 worker needs
ARM64-hosted MSVC and Windows x64 emulation. Set `DOTNET_BIN` to the absolute
path of the x64 .NET SDK in [`global.json`](../global.json).

Review [`mise.toml`](../mise.toml) and install the pinned Python, uv and
cbindgen tools from the SDK root. On Windows ARM64, for example:

```powershell
mise trust mise.toml
mise install python uv cargo:cbindgen
$env:DOTNET_BIN = 'C:\Program Files\dotnet\x64\dotnet.exe'
mise run --skip-tools sdk-tooling -- python -m distribution.verify_windows
```

The driver builds the x64 Rust DLL and bundled SQLite with the static CRT. It
verifies native exports and notices, then runs the Rust, C and managed checks
and an installed NuGet consumer. The Windows-only package and receipt go to
`build/windows/win-x64`, or to `win-x64` under `VM_RUNNER_ARTIFACTS_DIR` when set.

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

An ABI change requires matching native frameworks, headers, receipts and Windows
x64 DLLs, plus repacked per-runtime NuGet packages. Run binding and installed
consumer checks before advancing pins. Native builds and Windows acceptance
remain explicit maintainer operations.

Retain the production and build notices for arm64/x86_64 macOS and Windows x64,
including Windows notices during a macOS rebuild. See the [registry notice inventory](../ThirdParty/registry-notices.json)
for crate versions. Preserve the bundled SQLite disclaimer from
`libsqlite3-sys/sqlite3/sqlite3.h` alongside the crate's MIT license.

Builds use the local Rust notices and their [source and hash provenance](../ThirdParty/Rust/provenance.json).
Frameworks preserve the notices in `Resources/ThirdPartyNotices.txt`.
Windows and NuGet packages retain the original files.
