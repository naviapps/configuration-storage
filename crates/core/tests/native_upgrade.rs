use configuration_storage::Snapshot;
#[cfg(feature = "legacy-sqlite")]
#[path = "fixtures/legacy.rs"]
mod legacy;

use configuration_storage::{Configuration, ConfigurationStore};
#[cfg(feature = "legacy-sqlite")]
use configuration_storage::{ErrorCode, Failure};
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
    assert_eq!(store.load().unwrap(), Snapshot::Initialized(saved.clone()));
    assert_eq!(
        fs::read(root.join("store-owner")).unwrap(),
        format!("v2:{OWNER}").as_bytes()
    );
    assert!(root.join("store.lock").is_file());
    let primary = selected_native(root, "active-generation-v2", "GenerationsV2");
    let generation = saved.generation.as_str();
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
    assert_eq!(
        reopened.load().unwrap(),
        Snapshot::Initialized(saved.clone())
    );
    assert_eq!(reopened.read_backup().unwrap().snapshot, saved);
}

#[cfg(feature = "legacy-sqlite")]
#[test]
fn ordinary_checkpoint_rotation_requires_explicit_migration() {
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
    let Snapshot::Initialized(original) = store.load().unwrap() else {
        panic!("expected initialized store");
    };
    let old_backup = store.read_backup().unwrap();
    let generation = original.generation.as_str();
    let review = store.prepare_backup(generation).unwrap();
    assert_eq!(review.backup.unwrap(), old_backup);
    assert_eq!(
        store
            .create_backup(generation, &review.token)
            .unwrap_err()
            .code,
        ErrorCode::LegacyMigrationRequired
    );
    let refresh = store.refresh_checkpoint(generation, |_| -> Result<_, Failure> {
        panic!("ordinary refresh must not review a legacy checkpoint for replacement");
    });
    assert_eq!(
        refresh.unwrap_err().code,
        ErrorCode::LegacyMigrationRequired
    );
    assert_upgrade_has_not_started(root);
    assert_family_unchanged(&primary, &primary_family);
    assert_family_unchanged(&backup, &backup_family);

    fs::write(&primary, b"damaged legacy SQLite primary").unwrap();
    let refresh = store.refresh_checkpoint(generation, |_| -> Result<_, Failure> {
        panic!("ordinary refresh must not open a damaged legacy primary");
    });
    assert_eq!(
        refresh.unwrap_err().code,
        ErrorCode::LegacyMigrationRequired
    );
    assert!(!root.join("Recovery").exists());
    write_family(&primary, &primary_family);

    store.migrate_legacy().unwrap();
    assert_eq!(store.read_backup().unwrap().snapshot, old_backup.snapshot);
    let review = store.prepare_backup(generation).unwrap();
    let checkpoint = store.create_backup(generation, &review.token).unwrap();
    assert_eq!(checkpoint.snapshot, original);
    assert_eq!(
        store.load().unwrap(),
        Snapshot::Initialized(original.clone())
    );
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
    let Snapshot::Initialized(loaded) = writer.load().unwrap() else {
        panic!("expected initialized store");
    };
    assert_eq!(loaded.payload.as_slice(), committed.as_slice());
    let old_generation = loaded.generation.as_str();
    assert_eq!(writer.load_if_changed(old_generation).unwrap(), None);
    assert_eq!(
        writer.load_if_changed("previous").unwrap(),
        Some(Snapshot::Initialized(loaded.clone()))
    );
    let stale_restore = stale.prepare_restore(b"stale restore").unwrap();
    let old_backup = writer.read_backup().unwrap().snapshot;
    assert_eq!(
        old_backup.payload.as_slice(),
        &b"legacy checkpoint\0\xfe"[..]
    );
    assert_eq!(
        writer
            .save(Some(&"0".repeat(64)), b"wrong generation")
            .unwrap_err()
            .code,
        ErrorCode::LegacyMigrationRequired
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

    writer.migrate_legacy().unwrap();
    assert_eq!(
        writer.load().unwrap(),
        Snapshot::Initialized(loaded.clone())
    );
    let saved = writer
        .save(Some(old_generation), b"first native edit")
        .unwrap();
    assert_ne!(saved.generation, loaded.generation);
    assert_eq!(
        fs::read(root.join("store-owner")).unwrap(),
        format!("v2:{OWNER}").as_bytes()
    );
    let native = selected_native(root, "active-generation-v2", "GenerationsV2");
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
    assert_eq!(writer.load().unwrap(), Snapshot::Initialized(saved.clone()));
    assert_eq!(
        native,
        selected_native(root, "active-generation-v2", "GenerationsV2")
    );

    let generation = saved.generation.as_str();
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
    let Snapshot::Initialized(before) = store.load().unwrap() else {
        panic!("expected initialized store");
    };
    assert_eq!(before.payload.as_slice(), committed.as_slice());
    let backup = store.read_backup().unwrap();
    assert_eq!(backup.snapshot.payload.as_slice(), rescued.as_slice());
    assert_upgrade_has_not_started(root);
    assert_family_unchanged(&database, &original);

    let restored = store.restore_backup(&backup.token).unwrap();
    assert_eq!(restored.payload.as_slice(), rescued.as_slice());
    assert_ne!(restored.generation, before.generation);
    assert_eq!(
        store.load().unwrap(),
        Snapshot::Initialized(restored.clone())
    );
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

#[cfg(feature = "legacy-sqlite")]
#[test]
fn explicit_upgrade_keeps_distinct_wal_and_hot_rollback_snapshots() {
    let directory = tempfile::tempdir().unwrap();
    let root = directory.path();
    let primary = legacy_root(root);
    let incoming = tempfile::tempdir().unwrap();
    let wal_source = incoming.path().join("wal.sqlite");
    let database = legacy_database(&wal_source, b"checkpointed primary");
    database
        .execute_batch("PRAGMA journal_mode=WAL; PRAGMA wal_autocheckpoint=0;")
        .unwrap();
    let current = b"current primary in WAL";
    write_legacy_row(&database, current);
    let primary_family = family_bytes(&wal_source);
    assert!(primary_family[2].as_ref().unwrap().len() > 32);
    write_family(&primary, &primary_family);
    database.close().unwrap();

    let backup = root
        .join("Backups")
        .join(format!("{LEGACY_BACKUP_ID}.sqlite"));
    fs::create_dir(backup.parent().unwrap()).unwrap();
    fs::write(root.join("active-backup"), LEGACY_BACKUP_ID).unwrap();
    let rollback_source = incoming.path().join("rollback.sqlite");
    let original_checkpoint = vec![0x9a; 16 * 1024];
    let database = legacy_database(&rollback_source, &original_checkpoint);
    let before = fs::read(&rollback_source).unwrap();
    database
        .execute_batch("PRAGMA journal_mode=DELETE; PRAGMA synchronous=FULL; BEGIN IMMEDIATE;")
        .unwrap();
    write_legacy_row(&database, &vec![0xab; original_checkpoint.len()]);
    database.cache_flush().unwrap();
    let backup_family = family_bytes(&rollback_source);
    assert_ne!(backup_family[0].as_deref().unwrap(), before);
    assert!(backup_family[1].as_ref().unwrap().len() > 16);
    write_family(&backup, &backup_family);
    database.execute_batch("ROLLBACK").unwrap();
    database.close().unwrap();

    let store = ConfigurationStore::open_existing(configuration(root)).unwrap();
    let Snapshot::Initialized(loaded) = store.load().unwrap() else {
        panic!("expected initialized store");
    };
    let retained = store
        .read_snapshot_candidate(&format!("backup:{LEGACY_BACKUP_ID}"))
        .unwrap()
        .snapshot;
    assert_eq!(loaded.payload.as_slice(), current.as_slice());
    assert_eq!(retained.payload.as_slice(), original_checkpoint.as_slice());

    let competing = fs::OpenOptions::new()
        .read(true)
        .write(true)
        .open(root.join("store.lock"))
        .unwrap();
    competing.lock().unwrap();
    assert_eq!(store.migrate_legacy().unwrap_err().code, ErrorCode::Busy);
    drop(competing);
    assert_upgrade_has_not_started(root);

    store.migrate_legacy().unwrap();
    assert_eq!(store.load().unwrap(), Snapshot::Initialized(loaded.clone()));
    assert_eq!(store.read_backup().unwrap().snapshot, retained);
    let native_primary = selected_native(root, "active-generation-v2", "GenerationsV2");
    let native_backup = selected_native(root, "active-backup-v2", "BackupsV2");
    store.migrate_legacy().unwrap();
    assert_eq!(
        selected_native(root, "active-generation-v2", "GenerationsV2"),
        native_primary
    );
    assert_eq!(
        selected_native(root, "active-backup-v2", "BackupsV2"),
        native_backup
    );
    assert_family_unchanged(&primary, &primary_family);
    assert_family_unchanged(&backup, &backup_family);
    assert_eq!(
        fs::read_to_string(root.join("active-generation")).unwrap(),
        LEGACY_ID
    );
    assert_eq!(
        fs::read_to_string(root.join("active-backup")).unwrap(),
        LEGACY_BACKUP_ID
    );
}

#[cfg(feature = "legacy-sqlite")]
#[test]
fn explicit_upgrade_refuses_a_damaged_or_foreign_legacy_checkpoint() {
    for foreign in [false, true] {
        let directory = tempfile::tempdir().unwrap();
        let root = directory.path();
        let primary = legacy_root(root);
        legacy_database(&primary, b"verified primary")
            .close()
            .unwrap();
        let backup = root.join("Backups").join("snapshot.sqlite");
        fs::create_dir(backup.parent().unwrap()).unwrap();
        if foreign {
            legacy::create(
                &backup,
                "foreign.app",
                &Uuid::new_v4().to_string(),
                b"foreign",
            )
            .close()
            .unwrap();
        } else {
            fs::write(&backup, b"broken SQLite bytes").unwrap();
        }
        let backup_bytes = fs::read(&backup).unwrap();
        let store = ConfigurationStore::open_existing(configuration(root)).unwrap();
        assert_eq!(
            store.migrate_legacy().unwrap_err().code,
            if foreign {
                ErrorCode::OwnerMismatch
            } else {
                ErrorCode::InvalidStoredData
            }
        );
        assert_upgrade_has_not_started(root);
        assert_eq!(fs::read(backup).unwrap(), backup_bytes);
    }
}

#[cfg(feature = "legacy-sqlite")]
#[test]
fn explicit_upgrade_handles_empty_legacy_roots_and_metadata_only_backups() {
    let blank_directory = tempfile::tempdir().unwrap();
    let blank_root = blank_directory.path();
    fs::write(blank_root.join("store-owner"), OWNER).unwrap();
    fs::write(blank_root.join("store.lock"), []).unwrap();
    let blank = ConfigurationStore::open_existing(configuration(blank_root)).unwrap();
    blank.migrate_legacy().unwrap();
    assert_eq!(blank.load().unwrap(), Snapshot::Uninitialized);
    blank.save(None, b"first explicit settings").unwrap();

    let directory = tempfile::tempdir().unwrap();
    let root = directory.path();
    let primary = legacy_root(root);
    legacy_database(&primary, b"verified primary")
        .close()
        .unwrap();
    let metadata_directory = root.join("Backups");
    fs::create_dir(&metadata_directory).unwrap();
    let metadata = metadata_directory.join("Desktop.ini");
    fs::write(&metadata, b"file manager metadata").unwrap();
    let store = ConfigurationStore::open_existing(configuration(root)).unwrap();
    store.migrate_legacy().unwrap();
    assert!(!root.join("active-backup-v2").exists());
    let Snapshot::Initialized(snapshot) = store.load().unwrap() else {
        panic!("expected initialized store");
    };
    let generation = snapshot.generation;
    let preparation = store.prepare_backup(&generation).unwrap();
    assert!(preparation.backup.is_none());
    store
        .create_backup(&generation, &preparation.token)
        .unwrap();
    assert_eq!(fs::read(metadata).unwrap(), b"file manager metadata");
}

#[cfg(feature = "legacy-sqlite")]
#[test]
fn explicit_upgrade_converts_the_legacy_checkpoint_without_replacing_a_damaged_native_primary() {
    let directory = tempfile::tempdir().unwrap();
    let root = directory.path();
    let store = ConfigurationStore::open(configuration(root)).unwrap();
    store.save(None, b"initial native primary").unwrap();
    let primary = selected_native(root, "active-generation-v2", "GenerationsV2");
    fs::write(&primary, b"damaged primary").unwrap();
    let backup = root.join("Backups/snapshot.sqlite");
    fs::create_dir(backup.parent().unwrap()).unwrap();
    legacy_database(&backup, b"verified checkpoint")
        .close()
        .unwrap();
    let original_backup = store.read_backup().unwrap().snapshot;
    let backup_family = family_bytes(&backup);

    store.migrate_legacy().unwrap();
    assert_eq!(fs::read(&primary).unwrap(), b"damaged primary");
    assert_eq!(
        selected_native(root, "active-generation-v2", "GenerationsV2"),
        primary
    );
    let checkpoint = store.read_backup().unwrap();
    assert_eq!(checkpoint.snapshot, original_backup);
    assert_eq!(
        store.restore_backup(&checkpoint.token).unwrap().payload,
        original_backup.payload
    );
    assert_eq!(fs::read(primary).unwrap(), b"damaged primary");
    assert_family_unchanged(&backup, &backup_family);
}
