# ConfigurationStorage

Opaque, transactional configuration snapshots backed by a Rust engine and a synchronous C ABI.
The Swift product and module are `ConfigurationStorage`; its native framework is
`CConfigurationStorage.xcframework`. Swift requires Swift 6.3 and macOS 26 or later.
The Swift binding requires native ABI 15.

## Documentation

- [Swift usage](#explicit-writes).
- [Backup and recovery](docs/RECOVERY.md): checkpoint review, retained snapshots,
  raw recovery evidence and the portable-copy format.
- [Development](docs/development.md): first local test, contributor setup and
  distribution checks.

## Install with Swift Package Manager

Check out a reviewed SDK revision locally. Follow the
[dependency setup](docs/development.md#setup-and-source-layout), then run
`mise exec -- make prepare-native` in the SDK checkout. SwiftPM uses the
generated XCFramework under `Artifacts/`.

In the consumer's `Package.swift`, add the checkout as a local dependency
and select the `ConfigurationStorage` product. The example assumes the
two checkouts are siblings.

```swift
// swift-tools-version: 6.3
import PackageDescription

let package = Package(
  name: "StorageClient",
  platforms: [.macOS(.v26)],
  dependencies: [
    .package(path: "../configuration-storage"),
  ],
  targets: [
    .executableTarget(
      name: "StorageClient",
      dependencies: [
        .product(name: "ConfigurationStorage", package: "configuration-storage"),
      ]),
  ]
)
```

Import `ConfigurationStorage` from `Sources/StorageClient/` and run
`swift build` from the consumer checkout.

Clients using a direct SwiftPM Git dependency or the .NET library can keep
using the published revision `8f4b275196f2de390c000b8505320cc710726bd9`.
See its [SwiftPM guide](https://github.com/naviapps/configuration-storage/blob/8f4b275196f2de390c000b8505320cc710726bd9/README.md#install-with-swift-package-manager)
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

Rust owns file ownership, transactional writes, explicit generation conflicts, storage-format
and integrity checks, logical backups, backup identity rechecks and non-destructive restore.
Swift owns actor isolation, the native handle lifetime and conversion between owned native
results and immutable Swift values. Payloads cross the C ABI as opaque bytes independently of
JSON metadata. The SQLite storage format and portable recovery copy format remain unchanged.

The host chooses the directory and owner, payload schema, semantic validation, migrations,
editing baseline, save timing, retry/merge decisions, backup timing and recovery confirmation.
There is no application import, namespace inference, Defaults access, scheduler, automatic
save, migration policy, consent policy or UI in this package.

## Explicit writes

```swift
import ConfigurationStorage

let store = ConfigurationStore(
  configuration: .init(
    directory: storageDirectory, // Host-selected file URL.
    owner: "com.example.application",
    maximumPayloadBytes: 16 * 1024 * 1024))

let editingBase = try await store.load()
// The host decodes and validates editingBase.payload, then produces encodedDraft.
let saved = try await store.save(
  expectedGeneration: editingBase.generation,
  payload: encodedDraft)
```

Call `saveGeneration(expectedGeneration:payload:)` when retaining the encoded
draft locally. It performs the same transaction and returns the committed
generation. The Rust equivalent is `ConfigurationStore::save_generation`.

Construction performs no I/O. The first actor operation validates the configuration
and opens the store. Use an absolute file URL without `..` components. Store and
recovery-copy URLs accept an empty host or `localhost` and reject user information,
ports, queries, fragments, encoded slashes and NUL characters. Use
`URL(fileURLWithPath:)` for literal question marks or hashes. Mounted volumes use
their local file paths.

The engine resolves existing parent aliases before creating missing directories,
and an open handle keeps the resolved root if an alias changes. The managed root,
its subdirectories and files reject symbolic links. Payload limits default to
16 MiB and accept 1 byte through 64 MiB. Oversized save and restore requests fail
before encoding or opening a lazy store.

To require an existing owned store, use `ConfigurationStore(openingExisting: configuration)`.
To check admission immediately, await `ConfigurationStore.openExisting(configuration:)`.
That method corresponds to Rust `ConfigurationStore::open_existing`, C
`configuration_storage_store_open_existing`.
Only an absent root returns `storeMissing`; an unclaimed or foreign root returns
`ownerMismatch`. This mode never creates a root or lock. Opening checks ownership
and locking; snapshot validation happens during subsequent operations.
To open or claim a store immediately, await `ConfigurationStore.open(configuration:)`.

`ConfigurationSnapshot.generation` and `payload` are both `nil` for an uninitialized
store. An initialized empty payload is `Data()` with a generation. Keep the generation
associated with the snapshot being edited and pass it unchanged to `save`; `nil`
only initializes an uninitialized store. A stale generation fails with `.conflict`.
A later `load()` never advances the host's editing baseline. The opaque generation
depends on the stored write UUID, owner and verified payload digest. A changed
payload with a matching digest changes that generation even if the write UUID
is unchanged. Saving unchanged bytes with the current generation retains it.

Unreadable, foreign, missing selected or newer-format data must not be replaced
with a seed. Retained generations, backups and raw recovery evidence also prevent
an apparently empty selection from being treated as a fresh store.

Actors serialize their operations; other instances or processes can encounter `.busy`.
The host decides how to handle contention and conflicts. Cancellation before native
entry prevents I/O. Once synchronous native work begins, it runs to completion and
delivers its result, including a confirmed write after late cancellation.

Backup rotation requires `prepareBackup`, host validation of its held backup or
absence, and `createBackup` with the preparation token. Restore uses a separate
backup token. The [backup and recovery guide](docs/RECOVERY.md) covers review,
damaged checkpoints, retained snapshots and portable copies.

## Test fixtures

`ConfigurationStorageTestSupport` is an optional Swift product for explicitly owned
temporary stores. `ConfigurationStorageFixture` inspects opaque payloads and
installs deliberate corruption or write failures without exposing the runtime
schema to host tests. Import it only in test targets. Construction performs no I/O
and never cleans up a directory; the caller must own and retire its fixture.
Product payload schemas, previous product SQL fixtures and migration tests remain
in the host application. Ordinary consumers need only `ConfigurationStorage`.

## License

This project is available under the [MIT License](LICENSE). Third-party components
retain their original notices in [ThirdParty](ThirdParty).
