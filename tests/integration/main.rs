mod backup;
#[cfg(feature = "legacy-sqlite")]
mod cli;
#[cfg(feature = "legacy-sqlite")]
mod legacy;
#[cfg(feature = "legacy-sqlite")]
mod legacy_fixture;
mod recovery_copy;
mod restore;
mod snapshots;
mod store;

use configuration_storage::{BackupAction, Error, ErrorKind, Generation, Options, Store};
use std::{
    fmt::Debug,
    fs,
    ops::Deref,
    path::{Path, PathBuf},
};

const OWNER: &str = "com.example.fixture";
const PRIMARY_SELECTOR: &str = "active-generation-v2";
const BACKUP_SELECTOR: &str = "active-backup-v2";
const GENERATIONS: &str = "GenerationsV2";
const BACKUPS: &str = "BackupsV2";
const SIDECARS: [&str; 3] = ["-journal", "-wal", "-shm"];

struct Fixture {
    directory: tempfile::TempDir,
    store: Store,
}

impl Deref for Fixture {
    type Target = Store;

    fn deref(&self) -> &Store {
        &self.store
    }
}

impl Fixture {
    fn new() -> Self {
        let directory = tempfile::tempdir().unwrap();
        let store = Store::open(options(directory.path())).unwrap();
        Self { directory, store }
    }

    fn saved(payload: &[u8]) -> (Self, Generation) {
        let fixture = Self::new();
        let generation = fixture.save(None, payload).unwrap();
        (fixture, generation)
    }

    /// A store whose backup holds `backup` and whose current payload is `current`.
    fn backed_up(backup: &[u8], current: &[u8]) -> (Self, Generation) {
        let (fixture, generation) = Self::saved(backup);
        fixture.replace_backup(&generation).unwrap();
        let generation = fixture.save(Some(&generation), current).unwrap();
        (fixture, generation)
    }

    /// Another handle to the same store, as a second process would have.
    fn reopen(&self) -> Store {
        Store::open_existing(options(self.directory.path())).unwrap()
    }

    fn path(&self, name: impl AsRef<Path>) -> PathBuf {
        self.directory.path().join(name)
    }

    fn primary(&self) -> PathBuf {
        self.path(GENERATIONS)
            .join(self.selected(PRIMARY_SELECTOR) + ".snapshot")
    }

    fn backup(&self) -> PathBuf {
        self.path(BACKUPS)
            .join(self.selected(BACKUP_SELECTOR) + ".snapshot")
    }

    fn selected(&self, selector: &str) -> String {
        fs::read_to_string(self.path(selector)).unwrap()
    }

    fn payload(&self) -> Vec<u8> {
        self.load().unwrap().unwrap().payload
    }

    fn backup_payload(&self) -> Vec<u8> {
        self.review_backup().unwrap().payload().to_vec()
    }

    fn replace_backup(&self, generation: &Generation) -> Result<(), Error> {
        self.back_up(generation, |_| Ok(BackupAction::Replace))
    }
}

fn options(directory: &Path) -> Options {
    Options {
        max_payload_bytes: 4096,
        ..Options::new(directory, OWNER)
    }
}

#[track_caller]
fn kind<T: Debug>(result: Result<T, Error>) -> ErrorKind {
    result.unwrap_err().kind()
}

fn entries(directory: impl AsRef<Path>) -> Vec<PathBuf> {
    let mut entries: Vec<_> = fs::read_dir(directory)
        .unwrap()
        .map(|entry| entry.unwrap().path())
        .collect();
    entries.sort();
    entries
}

/// Every file below `directory` with its contents.
fn contents(directory: &Path) -> Vec<(PathBuf, Vec<u8>)> {
    entries(directory)
        .into_iter()
        .flat_map(|path| {
            if path.is_dir() {
                contents(&path)
            } else {
                vec![(path.clone(), fs::read(&path).unwrap())]
            }
        })
        .collect()
}

fn sidecar(path: &Path, suffix: &str) -> PathBuf {
    let mut name = path.as_os_str().to_owned();
    name.push(suffix);
    name.into()
}

fn hold_lock(directory: &Path) -> fs::File {
    let lock = fs::OpenOptions::new()
        .read(true)
        .write(true)
        .open(directory.join("store.lock"))
        .unwrap();
    lock.lock().unwrap();
    lock
}

#[track_caller]
fn assert_preserved(error: &Error, path: &Path) {
    let copy = error
        .recovery_directory()
        .expect("the error should name a recovery copy")
        .join(path.file_name().unwrap());
    assert_eq!(fs::read(copy).unwrap(), fs::read(path).unwrap());
}
