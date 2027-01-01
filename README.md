# Configuration Storage

Crash-safe storage for the settings of a desktop application, with conflict checks, a backup and
recovery.

- **No lost settings.** A save replaces the file atomically. If stored data cannot be read, the
  crate says so and never starts over with defaults.
- **No silent overwrites.** Every save names the version it was based on, so an old window or a
  second process gets a conflict instead of undoing newer changes.
- **Your format.** The payload is any bytes up to 64 MiB. Serialization, validation and the user
  interface stay in your application.

## Usage

```sh
cargo add configuration-storage
```

Load the settings, and pass their generation, the ID of the saved version, back when you save:

```rust,no_run
use configuration_storage::{Error, ErrorKind, Options, Store};

fn main() -> Result<(), Error> {
    let directory = "/Users/me/Library/Application Support/com.example.app/Settings";
    let store = Store::open(Options::new(directory, "com.example.app"))?;

    // `None` means a new store. Damaged data is an error.
    let (generation, mut settings) = match store.load()? {
        Some(snapshot) => (Some(snapshot.generation), snapshot.payload),
        None => (None, b"defaults".to_vec()),
    };

    settings.extend(b" and an edit");
    match store.save(generation.as_ref(), &settings) {
        Ok(_generation) => println!("Saved"),
        Err(error) if error.kind() == ErrorKind::Conflict => println!("Load again and merge"),
        Err(error) => return Err(error),
    }
    Ok(())
}
```

Give the store a directory of its own. It works on macOS, Windows and Linux. Calls block for file
access but never wait for a lock: if another process is using the store, they fail with `Busy`.

## Backups

Make a backup once your application has accepted the current settings. The closure sees the backup
that would be overwritten:

```rust,no_run
use configuration_storage::{BackupAction, Error, Generation, Store};

fn back_up(store: &Store, accepted: &Generation) -> Result<(), Error> {
    store.back_up(accepted, |existing| {
        if is_valid(&existing.payload) {
            Ok(BackupAction::Replace)
        } else {
            Ok(BackupAction::Retain)
        }
    })
}

fn is_valid(payload: &[u8]) -> bool {
    todo!("parse the settings")
}
```

`Retain` keeps the existing file next to the new backup. Damaged backups are always kept.

## Recovery

Restoring takes two steps. A review holds the exact bytes, and the restore stops if anything changed
since:

```rust,no_run
# use configuration_storage::{Error, Store};
fn recover(store: &Store) -> Result<(), Error> {
    let review = store.review_backup()?;
    if is_valid(review.payload()) {
        store.restore(&review)?;
    }
    Ok(())
}
# fn is_valid(_: &[u8]) -> bool { true }
```

| Source                    | Review with                                                                     |
| ------------------------- | ------------------------------------------------------------------------------- |
| The backup                | `review_backup`                                                                 |
| Replaced or kept files    | `review_snapshot`, with an ID from `snapshots` or `summarize_snapshots`         |
| An exported recovery copy | `review_payload`, after `RecoveryCopy::read`. Export with `RecoveryDestination` |
| An unsaved draft          | `review_payload`                                                                |

A restore keeps the file it replaces. An ordinary save does not, so the store is not a history.
`Error::recovery_directory` names a copy of the damaged files for inspection.

Checksums find accidental damage. They do not protect against someone who can write to the
directory, and the payload is not encrypted.

## Features

- `serde` serializes `Generation`, `ErrorKind` and `SnapshotSource`.
- `legacy-sqlite` converts the SQLite stores of development versions before 0.1 with
  `Store::migrate_legacy`. It needs a C compiler.

## Development

Run `mise run check` with [mise](https://mise.jdx.dev/) and a C compiler. The tests use temporary
stores.

## License

[MIT](https://github.com/naviapps/configuration-storage/blob/main/LICENSE)
