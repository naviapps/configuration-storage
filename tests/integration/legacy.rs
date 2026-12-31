use crate::{legacy_fixture as sqlite, *};
use configuration_storage::{Snapshot, SnapshotSource};
use rusqlite::{Connection, params};
use uuid::Uuid;

const LEGACY_BACKUP: &str = "Backups/snapshot.sqlite";

fn create_database(path: &Path, payload: &[u8]) -> Connection {
    sqlite::create(path, OWNER, &Uuid::new_v4().to_string(), payload)
}

/// Create a SQLite store and return its primary and fixed-name backup paths.
pub(crate) fn create_store(root: &Path, payload: &[u8], backup: Option<&[u8]>) -> [PathBuf; 2] {
    let id = Uuid::new_v4().to_string();
    fs::create_dir_all(root.join("Generations")).unwrap();
    fs::create_dir(root.join("Backups")).unwrap();
    fs::write(root.join("store-owner"), OWNER).unwrap();
    fs::write(root.join("store.lock"), []).unwrap();
    fs::write(root.join("active-generation"), &id).unwrap();
    let primary = root.join("Generations").join(format!("{id}.sqlite"));
    create_database(&primary, payload).close().unwrap();
    let path = root.join(LEGACY_BACKUP);
    if let Some(backup) = backup {
        create_database(&path, backup).close().unwrap();
    }
    [primary, path]
}

struct Legacy {
    fixture: Fixture,
    primary: PathBuf,
    backup: PathBuf,
}

impl Deref for Legacy {
    type Target = Fixture;

    fn deref(&self) -> &Fixture {
        &self.fixture
    }
}

impl Legacy {
    fn new(payload: &[u8], backup: Option<&[u8]>) -> Self {
        let directory = tempfile::tempdir().unwrap();
        let [primary, backup] = create_store(directory.path(), payload, backup);
        let store = Store::open_existing(options(directory.path())).unwrap();
        Self {
            fixture: Fixture { directory, store },
            primary,
            backup,
        }
    }

    fn snapshot(&self) -> Snapshot {
        self.load().unwrap().unwrap()
    }

    /// The old files, which nothing may change.
    fn legacy_files(&self) -> Vec<(PathBuf, Vec<u8>)> {
        let mut files = contents(&self.path("Generations"));
        files.extend(contents(&self.path("Backups")));
        for name in ["active-generation", "active-backup"] {
            files.extend(fs::read(self.path(name)).map(|bytes| (self.path(name), bytes)));
        }
        files
    }

    fn assert_not_migrated(&self) {
        assert_eq!(self.selected("store-owner"), OWNER);
        for name in [PRIMARY_SELECTOR, BACKUP_SELECTOR] {
            assert!(!self.path(name).exists());
        }
    }
}

/// Replace `path` with a database whose latest row exists only in the WAL.
fn write_wal(path: &Path, checkpointed: &[u8], committed: &[u8]) {
    let directory = tempfile::tempdir().unwrap();
    let source = directory.path().join("source.sqlite");
    let database = create_database(&source, checkpointed);
    database
        .execute_batch("PRAGMA journal_mode=WAL; PRAGMA wal_autocheckpoint=0;")
        .unwrap();
    sqlite::write(&database, OWNER, &Uuid::new_v4().to_string(), committed);
    copy_family(&source, path);
    let main = fs::read(path).unwrap();
    assert!(
        !main
            .windows(committed.len())
            .any(|bytes| bytes == committed)
    );
    assert!(sidecar(path, "-wal").is_file());
}

/// Replace `path` with a database that was interrupted while overwriting `committed`.
fn write_hot_journal(path: &Path, committed: &[u8]) {
    let directory = tempfile::tempdir().unwrap();
    let source = directory.path().join("source.sqlite");
    let database = create_database(&source, committed);
    database
        .execute_batch("PRAGMA journal_mode=DELETE; PRAGMA synchronous=FULL; BEGIN IMMEDIATE;")
        .unwrap();
    let nonce = Uuid::new_v4().to_string();
    sqlite::write(&database, OWNER, &nonce, &vec![0x24; committed.len()]);
    database.cache_flush().unwrap();
    copy_family(&source, path);
    let journal = fs::read(sidecar(path, "-journal")).unwrap();
    assert!(journal.starts_with(b"\xd9\xd5\x05\xf9\x20\xa1\x63\xd7"));
}

fn copy_family(source: &Path, target: &Path) {
    for suffix in ["", "-journal", "-wal", "-shm"] {
        if sidecar(source, suffix).exists() {
            fs::copy(sidecar(source, suffix), sidecar(target, suffix)).unwrap();
        }
    }
}

#[test]
fn a_legacy_store_can_be_read_but_not_changed() {
    let store = Legacy::new(b"current", Some(b"backup"));
    let snapshot = store.snapshot();
    let generation = &snapshot.generation;
    let before = contents(store.directory());
    assert_eq!(store.load_if_changed(generation).unwrap(), None);
    assert_eq!(store.backup_payload(), b"backup");
    for result in [
        store.save(Some(generation), b"new").map(drop),
        store.replace_backup(generation),
    ] {
        assert_eq!(kind(result), ErrorKind::LegacyFormat);
    }
    assert_eq!(contents(store.directory()), before);
}

#[test]
fn a_migration_keeps_payloads_generations_and_old_files() {
    let store = Legacy::new(b"", None);
    let current = b"current payload in the WAL";
    let backup = vec![0x9a; 4000];
    write_wal(&store.primary, b"checkpointed", current);
    let id = "9d9b5028-3cc1-4444-b7e1-4352dd509946";
    let backup_path = store.path(format!("Backups/{id}.sqlite"));
    write_hot_journal(&backup_path, &backup);
    fs::write(store.path("active-backup"), id).unwrap();
    let before = store.legacy_files();

    let snapshot = store.snapshot();
    assert_eq!(snapshot.payload, current);
    let kept = store.read_snapshot(&format!("backup:{id}")).unwrap();
    assert_eq!(kept.snapshot.payload, backup);
    let stale = store.review_payload(b"stale").unwrap();

    let lock = hold_lock(store.directory());
    assert_eq!(kind(store.migrate_legacy()), ErrorKind::Busy);
    drop(lock);
    store.assert_not_migrated();
    store.migrate_legacy().unwrap();
    assert_eq!(store.snapshot(), snapshot);
    let review = store.review_backup().unwrap();
    assert_eq!(review.generation(), Some(&kept.snapshot.generation));
    assert_eq!(review.payload(), backup);
    assert_eq!(store.selected("store-owner"), format!("v2:{OWNER}"));
    assert_eq!(kind(store.restore(&stale)), ErrorKind::Changed);

    let files = (store.primary(), store.fixture.backup());
    store.migrate_legacy().unwrap();
    assert_eq!((store.primary(), store.fixture.backup()), files);
    assert_eq!(store.legacy_files(), before);
    store.save(Some(&snapshot.generation), b"edit").unwrap();
}

#[test]
fn a_restore_or_rebuild_also_converts_the_store() {
    for rebuild in [false, true] {
        let store = Legacy::new(b"current", Some(b"backup"));
        let before = store.legacy_files();
        let generation = store.snapshot().generation;
        if rebuild {
            store.rebuild_backup(&generation).unwrap();
            assert_eq!(store.snapshot().generation, generation);
            assert_eq!(store.backup_payload(), b"current");
        } else {
            let review = store.review_backup().unwrap();
            store.restore(&review).unwrap();
            assert_eq!(store.payload(), b"backup");
            assert_eq!(store.backup_payload(), b"backup");
        }
        assert_eq!(store.selected("store-owner"), format!("v2:{OWNER}"));
        assert_eq!(store.legacy_files(), before);
    }
}

#[test]
fn a_damaged_or_foreign_backup_blocks_the_migration() {
    for (owner, expected) in [
        (None, ErrorKind::Damaged),
        (Some("com.example.other"), ErrorKind::OwnerMismatch),
    ] {
        let store = Legacy::new(b"current", None);
        match owner {
            Some(owner) => {
                let nonce = Uuid::new_v4().to_string();
                drop(sqlite::create(&store.backup, owner, &nonce, b"foreign"));
            }
            None => fs::write(&store.backup, b"damage").unwrap(),
        }
        let before = store.legacy_files();
        assert_eq!(kind(store.migrate_legacy()), expected);
        store.assert_not_migrated();
        assert_eq!(store.legacy_files(), before);
    }
}

#[test]
fn a_store_without_data_or_backup_can_be_migrated() {
    let directory = tempfile::tempdir().unwrap();
    fs::write(directory.path().join("store-owner"), OWNER).unwrap();
    fs::write(directory.path().join("store.lock"), []).unwrap();
    let store = Store::open(options(directory.path())).unwrap();
    store.migrate_legacy().unwrap();
    assert_eq!(store.load().unwrap(), None);
    store.save(None, b"first").unwrap();

    let store = Legacy::new(b"current", None);
    fs::write(store.path("Backups/Desktop.ini"), b"metadata").unwrap();
    store.migrate_legacy().unwrap();
    assert_eq!(kind(store.review_backup()), ErrorKind::BackupNotFound);
    store.replace_backup(&store.snapshot().generation).unwrap();
}

#[test]
fn a_legacy_backup_is_migrated_next_to_a_damaged_native_primary() {
    let (store, _) = Fixture::saved(b"current");
    fs::create_dir(store.path("Backups")).unwrap();
    create_database(&store.path(LEGACY_BACKUP), b"backup")
        .close()
        .unwrap();
    fs::write(store.primary(), b"damage").unwrap();
    let primary = store.primary();
    store.migrate_legacy().unwrap();
    assert_eq!(store.primary(), primary);
    let review = store.review_backup().unwrap();
    store.restore(&review).unwrap();
    assert_eq!(store.payload(), b"backup");
    assert_eq!(fs::read(primary).unwrap(), b"damage");
}

#[test]
fn desktop_metadata_does_not_affect_a_fixed_name_backup() {
    let store = Legacy::new(b"current", Some(b"backup"));
    let review = store.review_backup().unwrap();
    for name in [".DS_Store", "Desktop.ini", "Thumbs.db"] {
        fs::write(store.path("Backups").join(name), b"metadata").unwrap();
    }
    let page = store
        .snapshots(Some(SnapshotSource::Backup), None, 64)
        .unwrap();
    assert_eq!(page.snapshots.len(), 1);
    assert_eq!(page.snapshots[0].id, "backup:snapshot");
    assert_eq!(page.snapshots[0].selected, Some(true));
    store.restore(&review).unwrap();
    assert_eq!(store.payload(), b"backup");
}

#[test]
fn an_orphaned_backup_file_makes_the_selection_ambiguous() {
    let store = Legacy::new(b"current", Some(b"backup"));
    let orphan = format!("Backups/{}.sqlite-journal", Uuid::new_v4());
    fs::write(store.path(orphan), b"orphan").unwrap();
    let generation = store.snapshot().generation;
    assert_eq!(kind(store.review_backup()), ErrorKind::Damaged);
    assert_eq!(kind(store.migrate_legacy()), ErrorKind::Damaged);
    let kept = store.read_snapshot("backup:snapshot").unwrap();
    assert_eq!(kept.selected, None);
    assert_eq!(kept.snapshot.payload, b"backup");
    let before = store.legacy_files();
    store.rebuild_backup(&generation).unwrap();
    assert_eq!(store.legacy_files(), before);
}

#[test]
fn unreadable_backups_can_be_rebuilt_but_foreign_or_newer_ones_cannot() {
    for (sql, expected) in [
        ("UPDATE store_state SET payload=42", Ok(())),
        ("UPDATE store_state SET payload='text'", Ok(())),
        (
            "UPDATE store_state SET owner='other'",
            Err(ErrorKind::OwnerMismatch),
        ),
        ("PRAGMA user_version=2", Err(ErrorKind::UnsupportedVersion)),
    ] {
        for wal in [false, true] {
            let store = Legacy::new(b"current", Some(b"backup"));
            let database = Connection::open(&store.backup).unwrap();
            if wal {
                database
                    .execute_batch("PRAGMA journal_mode=WAL; PRAGMA wal_autocheckpoint=0;")
                    .unwrap();
            }
            database.execute_batch(sql).unwrap();
            // Closing the last connection would remove the WAL.
            let _open = wal.then_some(database);
            let before = store.legacy_files();
            assert_eq!(
                store
                    .rebuild_backup(&store.snapshot().generation)
                    .map_err(|error| error.kind()),
                expected,
                "{sql} {wal}"
            );
            assert_eq!(store.legacy_files(), before);
            if expected.is_ok() {
                assert_eq!(store.backup_payload(), b"current");
            } else {
                store.assert_not_migrated();
            }
        }
    }
}

#[test]
fn an_unexpected_schema_is_damage() {
    for sql in [
        "CREATE TRIGGER t BEFORE UPDATE ON store_state BEGIN SELECT RAISE(IGNORE); END",
        "CREATE VIEW v AS SELECT payload FROM store_state",
        "CREATE INDEX i ON store_state(owner)",
        "ALTER TABLE store_state ADD COLUMN extra TEXT",
        "UPDATE store_state SET payload=x'00'",
        "PRAGMA ignore_check_constraints=ON;
         INSERT INTO store_state SELECT 2, owner, generation, payload, digest FROM store_state",
    ] {
        let store = Legacy::new(b"current", None);
        Connection::open(&store.primary)
            .unwrap()
            .execute_batch(sql)
            .unwrap();
        let before = store.legacy_files();
        for result in [store.load().map(drop), store.migrate_legacy()] {
            let error = result.unwrap_err();
            assert_eq!(error.kind(), ErrorKind::Damaged, "{sql}");
            assert_preserved(&error, &store.primary);
        }
        assert_eq!(store.legacy_files(), before);
        store.assert_not_migrated();
    }
}

#[test]
fn ownership_is_checked_before_the_payload() {
    let store = Legacy::new(b"current", None);
    let database = Connection::open(&store.primary).unwrap();
    let oversized = vec![1; 4097];
    database
        .execute(
            "UPDATE store_state SET owner='other', payload=?1, digest=?2",
            params![oversized, sqlite::checksum(&oversized)],
        )
        .unwrap();
    assert_eq!(kind(store.load()), ErrorKind::OwnerMismatch);
    database
        .execute("UPDATE store_state SET owner=?1", [OWNER])
        .unwrap();
    assert_eq!(kind(store.load()), ErrorKind::Damaged);
}

#[test]
fn a_changed_payload_changes_the_generation_even_with_the_same_nonce() {
    let store = Legacy::new(b"current", None);
    let generation = store.snapshot().generation;
    Connection::open(&store.primary)
        .unwrap()
        .execute(
            "UPDATE store_state SET payload=?1, digest=?2",
            params![b"other", sqlite::checksum(b"other")],
        )
        .unwrap();
    assert_ne!(store.snapshot().generation, generation);
    assert_eq!(kind(store.rebuild_backup(&generation)), ErrorKind::Conflict);
}

#[test]
fn a_utf16_database_can_be_migrated() {
    let store = Legacy::new(b"current", None);
    let snapshot = store.snapshot();
    let original = Connection::open(&store.primary).unwrap();
    let schema: String = original
        .query_row("SELECT sql FROM sqlite_master", [], |row| row.get(0))
        .unwrap();
    let nonce: String = original
        .query_row("SELECT generation FROM store_state", [], |row| row.get(0))
        .unwrap();
    drop(original);
    fs::remove_file(&store.primary).unwrap();
    let database = Connection::open(&store.primary).unwrap();
    database
        .execute_batch(&format!(
            "PRAGMA encoding='UTF-16le'; {schema}; PRAGMA user_version=1;"
        ))
        .unwrap();
    sqlite::write(&database, OWNER, &nonce, b"current");
    let encoding: String = database
        .query_row("PRAGMA encoding", [], |row| row.get(0))
        .unwrap();
    assert_eq!(encoding, "UTF-16le");
    drop(database);
    store.migrate_legacy().unwrap();
    assert_eq!(store.snapshot(), snapshot);
}

#[test]
fn a_damaged_database_is_copied_once_with_its_journal() {
    let store = Legacy::new(b"current", None);
    fs::write(&store.primary, b"not SQLite").unwrap();
    let journal = sidecar(&store.primary, "-journal");
    fs::write(&journal, b"not a journal").unwrap();
    for result in [store.load().map(drop), store.migrate_legacy()] {
        let error = result.unwrap_err();
        assert_eq!(error.kind(), ErrorKind::Damaged);
        assert_preserved(&error, &store.primary);
        assert_preserved(&error, &journal);
        assert_eq!(entries(store.path("Recovery")).len(), 1);
    }

    let review = store.review_payload(b"imported").unwrap();
    fs::write(&journal, b"changed").unwrap();
    assert_eq!(kind(store.restore(&review)), ErrorKind::Changed);
    let before = store.legacy_files();
    store
        .restore(&store.review_payload(b"imported").unwrap())
        .unwrap();
    assert_eq!(store.payload(), b"imported");
    assert_eq!(store.legacy_files(), before);
}

#[test]
fn a_journal_that_names_another_file_is_refused() {
    let store = Legacy::new(b"current", None);
    let directory = tempfile::tempdir().unwrap();
    let outside = directory
        .path()
        .canonicalize()
        .unwrap()
        .join("other-mj0000009aa");
    let journal = sidecar(&store.primary.canonicalize().unwrap(), "-journal");
    let mut outside_bytes = journal.to_str().unwrap().as_bytes().to_vec();
    outside_bytes.push(0);
    fs::write(&outside, &outside_bytes).unwrap();
    fs::write(
        &journal,
        super_journal(&store.primary, outside.to_str().unwrap()),
    )
    .unwrap();
    let before = store.legacy_files();
    let error = store.load().unwrap_err();
    assert_eq!(error.kind(), ErrorKind::Damaged);
    assert_preserved(&error, &journal);
    assert_eq!(store.legacy_files(), before);
    assert_eq!(fs::read(outside).unwrap(), outside_bytes);
}

fn super_journal(database: &Path, name: &str) -> Vec<u8> {
    let database = fs::read(database).unwrap();
    let page = match u16::from_be_bytes(database[16..18].try_into().unwrap()) {
        1 => 65536,
        size => u32::from(size),
    };
    let magic = b"\xd9\xd5\x05\xf9\x20\xa1\x63\xd7";
    let mut journal = magic.to_vec();
    for value in [0, 0, database.len() as u32 / page, 512, page] {
        journal.extend(value.to_be_bytes());
    }
    journal.resize(512, 0);
    journal.extend((0x4000_0000 / page + 1).to_be_bytes());
    journal.extend(name.as_bytes());
    journal.extend((name.len() as u32).to_be_bytes());
    journal.extend(name.bytes().map(u32::from).sum::<u32>().to_be_bytes());
    journal.extend(magic);
    journal
}

#[test]
fn oversized_files_are_refused_before_they_are_read() {
    let store = Legacy::new(b"current", Some(b"backup"));
    let generation = store.snapshot().generation;
    let wal = sidecar(&store.primary, "-wal");
    let file = fs::File::create(&wal).unwrap();
    file.set_len(256 * 1024 * 1024 + 1).unwrap();
    let id = store.primary.file_stem().unwrap().to_str().unwrap();
    for result in [
        store.load().map(drop),
        store.review_payload(b"new").map(drop),
        store.review_backup().map(drop),
        store.rebuild_backup(&generation),
        store.read_snapshot(id).map(drop),
    ] {
        assert_eq!(kind(result), ErrorKind::TooLarge);
    }
    assert!(!store.path("Recovery").exists());
}

#[test]
fn old_snapshots_stay_listed_after_the_migration() {
    let store = Legacy::new(b"\0\x80\xff", None);
    let old = store.snapshot();
    let id = store.primary.file_stem().unwrap().to_str().unwrap();
    // A native file does not count until the store has switched formats.
    fs::create_dir(store.path(GENERATIONS)).unwrap();
    let premature = store.path(GENERATIONS).join(format!("{id}.snapshot"));
    fs::write(&premature, b"premature").unwrap();
    let ids = || -> Vec<_> {
        let page = store.snapshots(None, None, 64).unwrap();
        page.snapshots
            .into_iter()
            .map(|entry| (entry.id, entry.selected))
            .collect()
    };
    assert_eq!(ids(), [(id.to_owned(), Some(true))]);
    assert_eq!(
        kind(store.read_snapshot(&format!("native:{id}"))),
        ErrorKind::SnapshotNotFound
    );
    fs::remove_file(premature).unwrap();

    store.migrate_legacy().unwrap();
    store.save(Some(&old.generation), b"edit").unwrap();
    let native = format!("native:{}", store.selected(PRIMARY_SELECTOR));
    assert_eq!(ids(), [(id.to_owned(), Some(false)), (native, Some(true))]);
    let review = store.review_snapshot(id, Some(&old.generation)).unwrap();
    store.restore(&review).unwrap();
    assert_eq!(store.payload(), old.payload);
}
