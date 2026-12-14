#[cfg(feature = "legacy-sqlite")]
#[path = "fixtures/legacy.rs"]
mod legacy;

#[cfg(feature = "legacy-sqlite")]
use configuration_storage::ErrorCode;
use configuration_storage::{Configuration, ConfigurationStore};
#[cfg(feature = "legacy-sqlite")]
use rusqlite::Connection;
use std::{
    fs,
    path::{Path, PathBuf},
};
use uuid::Uuid;

const OWNER: &str = "native-upgrade.tests";
#[cfg(feature = "legacy-sqlite")]
const LEGACY_ID: &str = "32fe54b4-8f62-46ca-9012-07f11ec9483d";
#[cfg(feature = "legacy-sqlite")]
const LEGACY_BACKUP_ID: &str = "9d9b5028-3cc1-4444-b7e1-4352dd509946";
#[cfg(feature = "legacy-sqlite")]
const FAMILY_SUFFIXES: [&str; 4] = ["", "-journal", "-wal", "-shm"];

fn configuration(root: &Path) -> Configuration {
    Configuration {
        directory: root.to_owned(),
        owner: OWNER.into(),
        maximum_payload_bytes: 512 * 1024,
    }
}

#[cfg(feature = "legacy-sqlite")]
fn legacy_root(root: &Path) -> PathBuf {
    fs::write(root.join("store-owner"), OWNER).unwrap();
    fs::write(root.join("store.lock"), []).unwrap();
    fs::write(root.join("active-generation"), LEGACY_ID).unwrap();
    fs::create_dir(root.join("Generations")).unwrap();
    root.join("Generations").join(format!("{LEGACY_ID}.sqlite"))
}

#[cfg(feature = "legacy-sqlite")]
fn legacy_database(path: &Path, payload: &[u8]) -> Connection {
    legacy::create(path, OWNER, &Uuid::new_v4().to_string(), payload)
}

#[cfg(feature = "legacy-sqlite")]
fn write_legacy_row(database: &Connection, payload: &[u8]) {
    legacy::write(database, OWNER, &Uuid::new_v4().to_string(), payload);
}

#[cfg(feature = "legacy-sqlite")]
fn family_member(database: &Path, suffix: &str) -> PathBuf {
    let mut name = database.file_name().unwrap().to_owned();
    name.push(suffix);
    database.with_file_name(name)
}

#[cfg(feature = "legacy-sqlite")]
fn family_bytes(database: &Path) -> [Option<Vec<u8>>; 4] {
    FAMILY_SUFFIXES.map(|suffix| {
        let path = family_member(database, suffix);
        match fs::read(&path) {
            Ok(bytes) => Some(bytes),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => None,
            Err(error) => panic!("read {}: {error}", path.display()),
        }
    })
}

#[cfg(feature = "legacy-sqlite")]
fn write_family(database: &Path, bytes: &[Option<Vec<u8>>; 4]) {
    for (suffix, bytes) in FAMILY_SUFFIXES.into_iter().zip(bytes) {
        if let Some(bytes) = bytes {
            fs::write(family_member(database, suffix), bytes).unwrap();
        }
    }
}

#[cfg(feature = "legacy-sqlite")]
fn assert_family_unchanged(database: &Path, expected: &[Option<Vec<u8>>; 4]) {
    for ((suffix, actual), before) in FAMILY_SUFFIXES
        .into_iter()
        .zip(family_bytes(database))
        .zip(expected)
    {
        assert!(
            actual.as_ref() == before.as_ref(),
            "{} changed",
            family_member(database, suffix).display()
        );
    }
}

fn selected_native(root: &Path, selector: &str, directory: &str) -> PathBuf {
    let id = fs::read_to_string(root.join(selector)).unwrap();
    assert_eq!(Uuid::parse_str(&id).unwrap().to_string(), id);
    let selected = root.join(directory).join(format!("{id}.snapshot"));
    assert!(selected.is_file());
    selected
}

#[cfg(feature = "legacy-sqlite")]
fn assert_upgrade_has_not_started(root: &Path) {
    assert_eq!(
        fs::read(root.join("store-owner")).unwrap(),
        OWNER.as_bytes()
    );
    assert_eq!(
        fs::read(root.join("active-generation")).unwrap(),
        LEGACY_ID.as_bytes()
    );
    assert!(!root.join("active-generation-v2").exists());
    assert!(!root.join("active-backup-v2").exists());
    assert!(!root.join("Recovery").exists());
}

#[test]
fn new_writes_and_checkpoints_select_native_snapshots() {
    let directory = tempfile::tempdir().unwrap();
    let root = directory.path();
    let store = ConfigurationStore::open(configuration(root)).unwrap();
    let saved = store.save(None, b"first\0payload").unwrap();
    assert_eq!(store.load().unwrap(), saved);
    assert_eq!(
        fs::read(root.join("store-owner")).unwrap(),
        format!("v2:{OWNER}").as_bytes()
    );
    assert!(root.join("store.lock").is_file());
    let primary = selected_native(root, "active-generation-v2", "GenerationsV2");
    let generation = saved.generation.as_deref().unwrap();
    let preparation = store.prepare_backup(generation).unwrap();
    assert!(preparation.backup.is_none());
    assert_eq!(
        store
            .create_backup(generation, &preparation.token)
            .unwrap()
            .snapshot,
        saved
    );
    let backup = selected_native(root, "active-backup-v2", "BackupsV2");
    for path in [primary, backup] {
        let bytes = fs::read(path).unwrap();
        assert!(!bytes.starts_with(b"SQLite format 3\0"));
    }
    assert!(!root.join("active-generation").exists());
    assert!(!root.join("active-backup").exists());
    let reopened = ConfigurationStore::open_existing(configuration(root)).unwrap();
    assert_eq!(reopened.load().unwrap(), saved);
    assert_eq!(reopened.read_backup().unwrap().snapshot, saved);
}

#[cfg(feature = "legacy-sqlite")]
#[test]
fn first_checkpoint_upgrades_to_native_without_writing_legacy_files() {
    let directory = tempfile::tempdir().unwrap();
    let root = directory.path();
    let primary = legacy_root(root);
    legacy_database(&primary, b"working configuration")
        .close()
        .unwrap();
    let backup = root.join("Backups").join("snapshot.sqlite");
    fs::create_dir(backup.parent().unwrap()).unwrap();
    legacy_database(&backup, b"earlier configuration")
        .close()
        .unwrap();
    let primary_family = family_bytes(&primary);
    let backup_family = family_bytes(&backup);

    let store = ConfigurationStore::open_existing(configuration(root)).unwrap();
    let original = store.load().unwrap();
    let old_backup = store.read_backup().unwrap();
    let generation = original.generation.as_deref().unwrap();
    let review = store.prepare_backup(generation).unwrap();
    assert_eq!(review.backup.unwrap(), old_backup);
    assert_upgrade_has_not_started(root);

    let checkpoint = store.create_backup(generation, &review.token).unwrap();
    assert_eq!(checkpoint.snapshot, original);
    assert_eq!(store.load().unwrap(), original);
    assert_eq!(store.read_backup().unwrap(), checkpoint);
    assert_ne!(checkpoint.token, old_backup.token);
    assert_eq!(
        fs::read_to_string(root.join("store-owner")).unwrap(),
        format!("v2:{OWNER}")
    );
    selected_native(root, "active-generation-v2", "GenerationsV2");
    selected_native(root, "active-backup-v2", "BackupsV2");
    assert!(!root.join("active-backup").exists());
    assert_family_unchanged(&primary, &primary_family);
    assert_family_unchanged(&backup, &backup_family);

    let saved = store.save(Some(generation), b"first edit").unwrap();
    assert_ne!(saved.generation, original.generation);
    assert_eq!(store.read_backup().unwrap().snapshot, original);
}

#[cfg(feature = "legacy-sqlite")]
#[test]
fn wal_upgrade_keeps_the_sqlite_family_and_legacy_backup_intact() {
    let directory = tempfile::tempdir().unwrap();
    let root = directory.path();
    let database = legacy_root(root);
    let incoming = tempfile::tempdir().unwrap();
    let source = incoming.path().join("source.sqlite");
    let db = legacy_database(&source, b"checkpointed bytes");
    db.execute_batch("PRAGMA journal_mode=WAL; PRAGMA wal_autocheckpoint=0;")
        .unwrap();
    let committed = b"committed WAL payload\0\xff";
    write_legacy_row(&db, committed);
    let original = family_bytes(&source);
    assert!(original[2].as_ref().unwrap().len() > 32);
    assert!(original[3].is_some());
    assert!(
        !original[0]
            .as_ref()
            .unwrap()
            .windows(committed.len())
            .any(|bytes| bytes == committed)
    );
    write_family(&database, &original);
    db.close().unwrap();

    let backup_path = root.join("Backups").join("snapshot.sqlite");
    fs::create_dir(backup_path.parent().unwrap()).unwrap();
    legacy_database(&backup_path, b"legacy checkpoint\0\xfe")
        .close()
        .unwrap();
    let backup_family = family_bytes(&backup_path);

    let stale = ConfigurationStore::open_existing(configuration(root)).unwrap();
    let writer = ConfigurationStore::open(configuration(root)).unwrap();
    let loaded = writer.load().unwrap();
    assert_eq!(loaded.payload.as_deref(), Some(committed.as_slice()));
    let old_generation = loaded.generation.as_deref().unwrap();
    let stale_restore = stale.prepare_restore(b"stale restore").unwrap();
    let old_backup = writer.read_backup().unwrap().snapshot;
    assert_eq!(
        old_backup.payload.as_deref(),
        Some(&b"legacy checkpoint\0\xfe"[..])
    );
    assert_eq!(
        writer
            .save(Some(&"0".repeat(64)), b"wrong generation")
            .unwrap_err()
            .code,
        ErrorCode::Conflict
    );
    let legacy_lease = fs::OpenOptions::new()
        .read(true)
        .write(true)
        .open(root.join("store.lock"))
        .unwrap();
    legacy_lease.lock().unwrap();
    assert_eq!(
        writer.save(Some(old_generation), b"busy").unwrap_err().code,
        ErrorCode::Busy
    );
    drop(legacy_lease);
    assert_upgrade_has_not_started(root);
    assert_family_unchanged(&database, &original);
    assert_family_unchanged(&backup_path, &backup_family);

    let saved = writer
        .save(Some(old_generation), b"first native edit")
        .unwrap();
    assert_ne!(saved.generation, loaded.generation);
    assert_eq!(
        fs::read(root.join("store-owner")).unwrap(),
        format!("v2:{OWNER}").as_bytes()
    );
    let native = selected_native(root, "active-generation-v2", "GenerationsV2");
    assert!(!root.join("active-backup-v2").exists());
    assert_eq!(writer.read_backup().unwrap().snapshot, old_backup);
    assert_eq!(
        stale
            .save(Some(old_generation), b"stale writer")
            .unwrap_err()
            .code,
        ErrorCode::Conflict
    );
    assert_eq!(
        stale
            .restore_snapshot(b"stale restore", &stale_restore)
            .unwrap_err()
            .code,
        ErrorCode::RestoreChanged
    );
    assert_eq!(writer.load().unwrap(), saved);
    assert_eq!(
        native,
        selected_native(root, "active-generation-v2", "GenerationsV2")
    );

    let generation = saved.generation.as_deref().unwrap();
    let preparation = writer.prepare_backup(generation).unwrap();
    assert_eq!(preparation.backup.unwrap().snapshot, old_backup);
    let native_backup = writer
        .create_backup(generation, &preparation.token)
        .unwrap();
    assert_eq!(native_backup.snapshot, saved);
    assert_eq!(writer.read_backup().unwrap(), native_backup);
    selected_native(root, "active-backup-v2", "BackupsV2");
    assert_eq!(
        fs::read(root.join("active-generation")).unwrap(),
        LEGACY_ID.as_bytes()
    );
    assert!(!root.join("active-backup").exists());
    assert_family_unchanged(&database, &original);
    assert_family_unchanged(&backup_path, &backup_family);
}

#[cfg(feature = "legacy-sqlite")]
#[test]
fn restoring_a_legacy_backup_recovers_a_hot_journal_on_a_copy() {
    let directory = tempfile::tempdir().unwrap();
    let root = directory.path();
    let database = legacy_root(root);
    let committed = vec![0x42; 16 * 1024];
    let incoming = tempfile::tempdir().unwrap();
    let source = incoming.path().join("source.sqlite");
    let db = legacy_database(&source, &committed);
    let main_before = fs::read(&source).unwrap();
    db.execute_batch("PRAGMA journal_mode=DELETE; PRAGMA synchronous=FULL; BEGIN IMMEDIATE;")
        .unwrap();
    write_legacy_row(&db, &vec![0x24; committed.len()]);
    // Flush dirty pages while SQLite still holds the uncommitted transaction.
    db.cache_flush().unwrap();
    let original = family_bytes(&source);
    assert_ne!(original[0].as_deref().unwrap(), main_before);
    assert!(
        original[1]
            .as_deref()
            .unwrap()
            .starts_with(&[0xd9, 0xd5, 0x05, 0xf9, 0x20, 0xa1, 0x63, 0xd7])
    );
    write_family(&database, &original);
    db.execute_batch("ROLLBACK").unwrap();
    db.close().unwrap();

    let backup_path = root
        .join("Backups")
        .join(format!("{LEGACY_BACKUP_ID}.sqlite"));
    fs::create_dir(backup_path.parent().unwrap()).unwrap();
    let rescued = b"restored legacy backup\0";
    legacy_database(&backup_path, rescued).close().unwrap();
    fs::write(root.join("active-backup"), LEGACY_BACKUP_ID).unwrap();
    let backup_family = family_bytes(&backup_path);

    let store = ConfigurationStore::open_existing(configuration(root)).unwrap();
    let before = store.load().unwrap();
    assert_eq!(before.payload.as_deref(), Some(committed.as_slice()));
    let backup = store.read_backup().unwrap();
    assert_eq!(backup.snapshot.payload.as_deref(), Some(rescued.as_slice()));
    assert_upgrade_has_not_started(root);
    assert_family_unchanged(&database, &original);

    let restored = store.restore_backup(&backup.token).unwrap();
    assert_eq!(restored.payload.as_deref(), Some(rescued.as_slice()));
    assert_ne!(restored.generation, before.generation);
    assert_eq!(store.load().unwrap(), restored);
    selected_native(root, "active-generation-v2", "GenerationsV2");
    assert!(!root.join("active-backup-v2").exists());
    assert_eq!(
        store.restore_backup(&backup.token).unwrap_err().code,
        ErrorCode::BackupChanged
    );
    assert_eq!(store.read_backup().unwrap().snapshot, backup.snapshot);
    assert_family_unchanged(&database, &original);
    assert_family_unchanged(&backup_path, &backup_family);
    assert_eq!(
        fs::read(root.join("active-generation")).unwrap(),
        LEGACY_ID.as_bytes()
    );
    assert_eq!(
        fs::read(root.join("active-backup")).unwrap(),
        LEGACY_BACKUP_ID.as_bytes()
    );
}
