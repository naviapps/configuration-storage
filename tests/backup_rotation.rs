use configuration_storage::Snapshot;
#[cfg(feature = "legacy-sqlite")]
#[path = "fixtures/legacy.rs"]
mod legacy;

use configuration_storage::{
    BackupSnapshot, CheckpointAction, Configuration, ConfigurationStore, ErrorCode, Failure,
};
#[cfg(feature = "legacy-sqlite")]
use rusqlite::{Connection, params};
use std::{
    fs,
    path::{Path, PathBuf},
};
use uuid::Uuid;

const OWNER: &str = "rotation.tests";
const BACKUP_SELECTOR: &str = "active-backup-v2";
const BACKUPS: &str = "BackupsV2";

fn open(root: &Path) -> ConfigurationStore {
    ConfigurationStore::open(Configuration {
        directory: root.to_owned(),
        owner: OWNER.into(),
        maximum_payload_bytes: 1024,
    })
    .unwrap()
}

fn native_snapshot_path(root: &Path, selector: &str, directory: &str) -> PathBuf {
    let id = fs::read_to_string(root.join(selector)).unwrap();
    assert_eq!(Uuid::parse_str(&id).unwrap().to_string(), id);
    root.join(directory).join(format!("{id}.snapshot"))
}
fn backup_path(root: &Path) -> PathBuf {
    native_snapshot_path(root, BACKUP_SELECTOR, BACKUPS)
}
fn primary_path(root: &Path) -> PathBuf {
    native_snapshot_path(root, "active-generation-v2", "GenerationsV2")
}
fn checkpoint(store: &ConfigurationStore, generation: &str) -> BackupSnapshot {
    let preparation = store.prepare_backup(generation).unwrap();
    store.create_backup(generation, &preparation.token).unwrap()
}

#[cfg(feature = "legacy-sqlite")]
fn legacy_database(path: &Path, payload: &[u8]) {
    legacy::create(path, OWNER, &Uuid::new_v4().to_string(), payload)
        .close()
        .unwrap();
}

#[cfg(feature = "legacy-sqlite")]
fn legacy_primary(root: &Path, payload: &[u8]) -> PathBuf {
    let id = Uuid::new_v4().to_string();
    fs::write(root.join("store-owner"), OWNER).unwrap();
    fs::write(root.join("store.lock"), []).unwrap();
    fs::write(root.join("active-generation"), &id).unwrap();
    fs::create_dir(root.join("Generations")).unwrap();
    let path = root.join("Generations").join(format!("{id}.sqlite"));
    legacy_database(&path, payload);
    path
}

#[cfg(feature = "legacy-sqlite")]
fn legacy_backup_path(root: &Path) -> PathBuf {
    root.join("Backups/snapshot.sqlite")
}

#[cfg(feature = "legacy-sqlite")]
fn replace_legacy_payload(connection: &Connection, payload: &[u8]) {
    connection
        .execute(
            "UPDATE store_state SET payload=?1,digest=?2 WHERE id=1",
            params![payload, legacy::checksum(payload)],
        )
        .unwrap();
}

#[cfg(feature = "legacy-sqlite")]
#[test]
fn legacy_checkpoint_keeps_the_verified_row_without_copying_unused_pages() {
    let fixture = tempfile::tempdir().unwrap();
    let root = fixture.path();
    let primary = legacy_primary(root, &vec![23; 1024 * 1024]);
    let connection = Connection::open(&primary).unwrap();
    replace_legacy_payload(&connection, b"small snapshot");
    let unused_pages: i64 = connection
        .query_row("PRAGMA freelist_count", [], |row| row.get(0))
        .unwrap();
    assert!(unused_pages > 0);
    let nonce: String = connection
        .query_row("SELECT generation FROM store_state", [], |row| row.get(0))
        .unwrap();
    connection
        .execute(
            "UPDATE store_state SET generation=?1",
            [format!("urn:uuid:{nonce}")],
        )
        .unwrap();
    drop(connection);
    let source_bytes = fs::read(&primary).unwrap();
    let store = open(root);
    let Snapshot::Initialized(current) = store.load().unwrap() else {
        panic!("expected initialized store");
    };

    store.migrate_legacy().unwrap();
    let saved = checkpoint(&store, current.generation.as_str());
    assert_eq!(saved.snapshot, current);
    assert_eq!(store.read_backup().unwrap(), saved);
    assert_eq!(fs::read(&primary).unwrap(), source_bytes);
    let backup = backup_path(root);
    assert!(fs::metadata(backup).unwrap().len() < source_bytes.len() as u64);
}

#[test]
fn selected_backup_observations_keep_exact_fractional_file_dates() {
    use std::time::{Duration, UNIX_EPOCH};

    let fixture = tempfile::tempdir().unwrap();
    let store = open(fixture.path());
    let snapshot = store.save(None, b"retained backup").unwrap();
    let generation = snapshot.generation.as_str();
    let published = checkpoint(&store, generation);
    let path = backup_path(fixture.path());
    let original = fs::read(&path).unwrap();
    let file = fs::OpenOptions::new().write(true).open(&path).unwrap();
    for (date, seconds) in [
        (UNIX_EPOCH - Duration::from_millis(1250), -1.25),
        (UNIX_EPOCH - Duration::from_nanos(100), -1e-7),
        (UNIX_EPOCH, 0.0),
        (UNIX_EPOCH + Duration::from_nanos(200), 2e-7),
        (UNIX_EPOCH + Duration::from_millis(1250), 1.25),
    ] {
        file.set_modified(date).unwrap();
        let backup = store.read_backup().unwrap();
        assert_eq!(backup.modified_at, seconds);
        assert_eq!(backup.snapshot, snapshot);
        assert_eq!(backup.token, published.token);
        assert_eq!(
            store.prepare_backup(generation).unwrap().backup,
            Some(backup)
        );
        assert_eq!(fs::read(&path).unwrap(), original);
        assert_eq!(
            store.load().unwrap(),
            Snapshot::Initialized(snapshot.clone())
        );
    }
}

#[test]
fn rotation_rejects_backup_replaced_after_host_review() {
    let fixture = tempfile::tempdir().unwrap();
    let root = fixture.path().join("store");
    let store = open(&root);
    let first = store.save(None, b"reviewed backup").unwrap();
    checkpoint(&store, first.generation.as_str());
    let current = store
        .save(Some(first.generation.as_str()), b"current primary")
        .unwrap();
    let generation = current.generation.as_str();
    let reviewed = store.prepare_backup(generation).unwrap();
    assert_eq!(
        reviewed.backup.unwrap().snapshot.payload.as_slice(),
        b"reviewed backup".as_slice()
    );

    let rival_root = fixture.path().join("rival");
    let rival = open(&rival_root);
    let unreviewed = rival.save(None, b"unreviewed opaque backup").unwrap();
    checkpoint(&rival, unreviewed.generation.as_str());
    let replacement = fs::read(backup_path(&rival_root)).unwrap();
    fs::write(backup_path(&root), &replacement).unwrap();
    let error = store
        .create_backup(generation, &reviewed.token)
        .unwrap_err();
    assert_eq!(error.code, ErrorCode::BackupChanged);
    assert_eq!(fs::read(backup_path(&root)).unwrap(), replacement);
    assert_eq!(
        store.load().unwrap(),
        Snapshot::Initialized(current.clone())
    );
}

#[test]
fn preparation_exposes_opaque_future_and_malformed_product_payloads_without_rotation() {
    for payload in [
        br#"{"version":999,"unknown":"retain me"}"#.as_slice(),
        b"not product JSON",
        b"",
    ] {
        let fixture = tempfile::tempdir().unwrap();
        let store = open(fixture.path());
        let first = store.save(None, payload).unwrap();
        checkpoint(&store, first.generation.as_str());
        let current = store
            .save(Some(first.generation.as_str()), b"valid current product")
            .unwrap();
        let path = backup_path(fixture.path());
        let raw = fs::read(&path).unwrap();
        let preparation = store.prepare_backup(current.generation.as_str()).unwrap();
        let backup = preparation.backup.unwrap();
        assert_eq!(backup.snapshot, first);
        assert_eq!(backup.snapshot.payload.as_slice(), payload);
        assert_eq!(backup, store.read_backup().unwrap());
        // A host that rejects these bytes simply withholds create_backup: preparation
        // neither rotates nor routes opaque product data through raw-damage rebuild.
        assert_eq!(fs::read(path).unwrap(), raw);
        assert_eq!(
            store.load().unwrap(),
            Snapshot::Initialized(current.clone())
        );
        assert!(!fixture.path().join("Recovery").exists());
    }
}

#[test]
fn checkpoint_refresh_preserves_rejected_bytes_and_binds_reconstruction_to_review() {
    let fixture = tempfile::tempdir().unwrap();
    let root = fixture.path();
    let store = open(root);
    let original = store.save(None, b"opaque checkpoint").unwrap();
    let initial = store
        .refresh_checkpoint::<Failure>(original.generation.as_str(), |_| {
            panic!("No selected checkpoint needs validation")
        })
        .unwrap();
    assert_eq!(initial.snapshot, original);
    let retained = backup_path(root);
    let retained_bytes = fs::read(&retained).unwrap();
    let current = store
        .save(Some(original.generation.as_str()), b"current primary")
        .unwrap();
    let generation = current.generation.as_str();
    let baseline = store.read_backup().unwrap();
    assert_eq!(baseline.snapshot, initial.snapshot);

    let rejected = store
        .refresh_checkpoint::<Failure>(generation, |snapshot| {
            assert_eq!(snapshot, &original);
            Err(Failure::new(ErrorCode::InvalidConfiguration))
        })
        .unwrap_err();
    assert_eq!(rejected.code, ErrorCode::InvalidConfiguration);
    assert_eq!(fs::read(&retained).unwrap(), retained_bytes);
    assert_eq!(store.read_backup().unwrap(), baseline);

    let changed = store
        .refresh_checkpoint::<Failure>(generation, |snapshot| {
            assert_eq!(snapshot, &original);
            assert_eq!(checkpoint(&store, generation).snapshot, current);
            Ok(CheckpointAction::Rebuild)
        })
        .unwrap_err();
    assert_eq!(changed.code, ErrorCode::BackupChanged);
    assert_eq!(store.read_backup().unwrap().snapshot, current);
    assert_eq!(backup_path(root), retained);

    let retained_bytes = fs::read(&retained).unwrap();
    let rebuilt = store
        .refresh_checkpoint::<Failure>(generation, |_| Ok(CheckpointAction::Rebuild))
        .unwrap();
    assert_eq!(rebuilt.snapshot, current);
    assert_ne!(backup_path(root), retained);
    assert_eq!(fs::read(&retained).unwrap(), retained_bytes);
    assert_eq!(
        store.load().unwrap(),
        Snapshot::Initialized(current.clone())
    );
}

#[test]
fn checkpoint_preparation_preserves_primary_damage_before_reporting_a_stale_generation() {
    let fixture = tempfile::tempdir().unwrap();
    let root = fixture.path();
    let store = ConfigurationStore::open(Configuration {
        directory: root.to_owned(),
        owner: OWNER.into(),
        maximum_payload_bytes: 128 * 1024,
    })
    .unwrap();
    let stale = store.save_generation(None, b"previous").unwrap();
    let payload = vec![0xff; 128 * 1024];
    store.save_generation(Some(&stale), &payload).unwrap();
    let primary = primary_path(root);
    let mut damaged = fs::read(&primary).unwrap();
    *damaged.last_mut().unwrap() ^= 1;
    fs::write(&primary, &damaged).unwrap();

    for failure in [
        store.prepare_backup(&stale).unwrap_err(),
        store.prepare_backup_rebuild(&stale).unwrap_err(),
        store
            .refresh_checkpoint::<Failure>(&stale, |_| panic!("Primary verification failed"))
            .unwrap_err(),
    ] {
        assert_eq!(failure.code, ErrorCode::InvalidStoredData);
        let recovery = failure.recovery_directory.unwrap();
        assert_eq!(
            fs::read(recovery.join(primary.file_name().unwrap())).unwrap(),
            damaged
        );
    }
    assert_eq!(fs::read(primary).unwrap(), damaged);
    assert!(!root.join(BACKUP_SELECTOR).exists());
}

#[test]
fn checkpoint_refresh_rejects_rotation_when_the_callback_changes_the_backup() {
    let fixture = tempfile::tempdir().unwrap();
    let store = open(fixture.path());
    let original = store.save(None, b"old checkpoint").unwrap();
    let generation = original.generation.as_str();
    checkpoint(&store, generation);
    let current = store.save(Some(generation), b"current primary").unwrap();
    let generation = current.generation.as_str();

    let result = store.refresh_checkpoint::<Failure>(generation, |snapshot| {
        assert_eq!(snapshot, &original);
        assert_eq!(checkpoint(&store, generation).snapshot, current);
        Ok(CheckpointAction::Rotate)
    });

    assert_eq!(result.unwrap_err().code, ErrorCode::BackupChanged);
    assert_eq!(store.read_backup().unwrap().snapshot, current);
    assert_eq!(
        store.load().unwrap(),
        Snapshot::Initialized(current.clone())
    );
}

#[cfg(feature = "legacy-sqlite")]
#[test]
fn legacy_checkpoint_invalidates_reviewed_absence_and_is_superseded_by_native_checkpoint() {
    let fixture = tempfile::tempdir().unwrap();
    let root = fixture.path();
    let store = open(root);
    let current = store.save(None, b"current").unwrap();
    let generation = current.generation.as_str();
    let preparation = store.prepare_backup(generation).unwrap();
    assert!(preparation.backup.is_none());
    assert!(!root.join(BACKUPS).exists());
    assert!(!root.join("Backups").exists());

    fs::create_dir(root.join("Backups")).unwrap();
    let path = legacy_backup_path(root);
    legacy_database(&path, b"new unreviewed backup");
    let raw = fs::read(&path).unwrap();
    assert_eq!(
        store
            .create_backup(generation, &preparation.token)
            .unwrap_err()
            .code,
        ErrorCode::BackupChanged
    );
    assert_eq!(fs::read(&path).unwrap(), raw);
    assert!(!root.join(BACKUPS).exists());

    let review = store.prepare_backup(generation).unwrap();
    assert_eq!(
        review.backup.unwrap().snapshot.payload.as_slice(),
        b"new unreviewed backup".as_slice()
    );
    assert_eq!(
        store
            .create_backup(generation, &review.token)
            .unwrap_err()
            .code,
        ErrorCode::LegacyMigrationRequired
    );
    assert_eq!(fs::read(&path).unwrap(), raw);
    assert!(!root.join(BACKUPS).exists());
    store.migrate_legacy().unwrap();
    let review = store.prepare_backup(generation).unwrap();
    let native = store.create_backup(generation, &review.token).unwrap();
    assert_eq!(native.snapshot, current);
    assert_eq!(store.read_backup().unwrap(), native);

    let selected = backup_path(root);
    let native_bytes = fs::read(&selected).unwrap();
    let marker = root.join(BACKUP_SELECTOR);
    fs::remove_file(&marker).unwrap();
    assert_eq!(
        store.read_backup().unwrap_err().code,
        ErrorCode::InvalidStoredData
    );
    fs::write(marker, b"invalid native selector").unwrap();
    assert_eq!(
        store.read_backup().unwrap_err().code,
        ErrorCode::InvalidStoredData
    );
    assert_eq!(fs::read(selected).unwrap(), native_bytes);
    assert_eq!(fs::read(path).unwrap(), raw);
}

#[test]
fn backup_created_by_another_handle_invalidates_prepared_absence() {
    let fixture = tempfile::tempdir().unwrap();
    let store = open(fixture.path());
    let saved = store.save(None, &[0, 255, 128]).unwrap();
    let generation = saved.generation.as_str();
    let absent = store.prepare_backup(generation).unwrap();
    assert!(absent.backup.is_none());

    let other = open(fixture.path());
    let created = checkpoint(&other, generation);
    assert_eq!(created.snapshot, saved);
    assert_eq!(
        store
            .create_backup(generation, &absent.token)
            .unwrap_err()
            .code,
        ErrorCode::BackupChanged
    );
    assert_eq!(store.read_backup().unwrap(), created);
    assert_eq!(store.load().unwrap(), Snapshot::Initialized(saved.clone()));
}

#[test]
fn same_snapshot_rebuild_invalidates_older_rotation_and_restore_tokens() {
    let fixture = tempfile::tempdir().unwrap();
    let store = open(fixture.path());
    let saved = store.save(None, &[42, 0, 254]).unwrap();
    let generation = saved.generation.as_str();
    let original = checkpoint(&store, generation);
    let reviewed = store.prepare_backup(generation).unwrap();
    assert_eq!(reviewed.backup.as_ref(), Some(&original));

    let rebuild = store.prepare_backup_rebuild(generation).unwrap();
    let replacement = store.rebuild_backup(generation, &rebuild).unwrap();
    assert_eq!(replacement.snapshot, original.snapshot);
    assert_ne!(replacement.token, original.token);
    assert_eq!(
        store.restore_backup(&original.token).unwrap_err().code,
        ErrorCode::BackupChanged
    );
    assert_eq!(
        store
            .create_backup(generation, &reviewed.token)
            .unwrap_err()
            .code,
        ErrorCode::BackupChanged
    );
    assert_eq!(store.read_backup().unwrap(), replacement);
    assert_eq!(store.load().unwrap(), Snapshot::Initialized(saved.clone()));

    let fresh = store.prepare_backup(generation).unwrap();
    assert_eq!(fresh.backup.as_ref(), Some(&replacement));
    assert_eq!(
        store.create_backup(generation, &fresh.token).unwrap(),
        replacement
    );
}

#[test]
fn native_backup_removal_selector_or_sidecar_change_rejects_rotation() {
    for change in ["removal", "selector", "journal", "wal", "shm"] {
        let fixture = tempfile::tempdir().unwrap();
        let store = open(fixture.path());
        let first = store.save(None, b"old").unwrap();
        checkpoint(&store, first.generation.as_str());
        let current = store
            .save(Some(first.generation.as_str()), b"current")
            .unwrap();
        let generation = current.generation.as_str();
        let preparation = store.prepare_backup(generation).unwrap();
        let path = backup_path(fixture.path());
        match change {
            "removal" => fs::remove_file(&path).unwrap(),
            "selector" => {
                fs::write(fixture.path().join(BACKUP_SELECTOR), b"invalid selector").unwrap()
            }
            suffix => fs::write(
                format!("{}-{suffix}", path.display()),
                b"unreviewed sidecar",
            )
            .unwrap(),
        }
        assert_eq!(
            store
                .create_backup(generation, &preparation.token)
                .unwrap_err()
                .code,
            ErrorCode::BackupChanged,
            "{change}"
        );
        assert_eq!(
            store.load().unwrap(),
            Snapshot::Initialized(current.clone())
        );
        // Revision checking must precede opening or recovering the changed backup.
        assert!(!fixture.path().join("Recovery").exists());
    }
}

#[test]
fn primary_changes_after_review_reject_rotation_without_touching_backup() {
    let fixture = tempfile::tempdir().unwrap();
    let store = open(fixture.path());
    let first = store.save(None, b"old").unwrap();
    checkpoint(&store, first.generation.as_str());
    let current = store
        .save(Some(first.generation.as_str()), b"reviewed primary")
        .unwrap();
    let generation = current.generation.as_str();
    let preparation = store.prepare_backup(generation).unwrap();
    let path = backup_path(fixture.path());
    let raw = fs::read(&path).unwrap();
    store.save(Some(generation), b"unreviewed primary").unwrap();
    assert_eq!(
        store
            .create_backup(generation, &preparation.token)
            .unwrap_err()
            .code,
        ErrorCode::BackupChanged
    );
    assert_eq!(fs::read(path).unwrap(), raw);
}

#[cfg(feature = "legacy-sqlite")]
#[test]
fn legacy_payload_change_with_the_same_nonce_invalidates_checkpoint_review_and_generation() {
    let fixture = tempfile::tempdir().unwrap();
    let root = fixture.path();
    let primary = legacy_primary(root, b"host validated primary");
    let backup = legacy_backup_path(root);
    fs::create_dir(backup.parent().unwrap()).unwrap();
    legacy_database(&backup, b"legacy checkpoint");
    let raw = fs::read(&backup).unwrap();
    let store = open(root);
    let Snapshot::Initialized(original) = store.load().unwrap() else {
        panic!("expected initialized store");
    };
    let generation = original.generation.as_str();
    let preparation = store.prepare_backup(generation).unwrap();
    assert!(preparation.backup.is_some());
    replace_legacy_payload(&Connection::open(primary).unwrap(), b"new valid digest");
    assert_eq!(
        store
            .create_backup(generation, &preparation.token)
            .unwrap_err()
            .code,
        ErrorCode::BackupChanged
    );
    assert_eq!(
        store.prepare_backup(generation).unwrap_err().code,
        ErrorCode::Conflict
    );
    let Snapshot::Initialized(updated) = store.load().unwrap() else {
        panic!("expected initialized store");
    };
    assert_ne!(updated.generation, original.generation);
    assert_eq!(updated.payload.as_slice(), b"new valid digest".as_slice());
    assert_eq!(fs::read(backup).unwrap(), raw);
    assert!(!root.join(BACKUPS).exists());
}

#[test]
fn rotation_tokens_are_required_and_distinct_from_restore_and_rebuild_tokens() {
    let fixture = tempfile::tempdir().unwrap();
    let store = open(fixture.path());
    let current = store.save(None, b"current").unwrap();
    let generation = current.generation.as_str();
    let backup = checkpoint(&store, generation);
    let preparation = store.prepare_backup(generation).unwrap();
    assert_eq!(preparation.backup.as_ref(), Some(&backup));
    let rebuild = store.prepare_backup_rebuild(generation).unwrap();
    let portable_restore = store.prepare_restore(b"current").unwrap();
    for token in ["", "wrong", &backup.token, &rebuild, &portable_restore] {
        assert_eq!(
            store.create_backup(generation, token).unwrap_err().code,
            ErrorCode::BackupChanged
        );
    }
    assert_eq!(
        store
            .rebuild_backup(generation, &preparation.token)
            .unwrap_err()
            .code,
        ErrorCode::BackupChanged
    );
    assert_eq!(
        store.restore_backup(&preparation.token).unwrap_err().code,
        ErrorCode::BackupChanged
    );
    // A successful no-op still requires a matching review, and does not consume it.
    assert_eq!(
        store.create_backup(generation, &preparation.token).unwrap(),
        backup
    );
    assert_eq!(
        store.create_backup(generation, &preparation.token).unwrap(),
        backup
    );
}

#[test]
fn backup_restore_tokens_bind_the_reviewed_primary_selection() {
    let fixture = tempfile::tempdir().unwrap();
    let root = fixture.path();
    let store = open(root);
    let original = store.save(None, b"reviewed original backup").unwrap();
    let previous = checkpoint(&store, original.generation.as_str());
    let path = backup_path(root);
    let checkpoint_bytes = fs::read(&path).unwrap();
    let other = open(root);
    let current = other
        .save(Some(original.generation.as_str()), b"current primary")
        .unwrap();
    let generation = current.generation.as_str();
    let primary = primary_path(root);
    let raw = fs::read(&primary).unwrap();

    assert_eq!(
        store.restore_backup(&previous.token).unwrap_err().code,
        ErrorCode::BackupChanged
    );
    assert_eq!(primary_path(root), primary);
    assert_eq!(fs::read(&path).unwrap(), checkpoint_bytes);
    assert_eq!(
        store.load().unwrap(),
        Snapshot::Initialized(current.clone())
    );

    let observed = store.read_backup().unwrap();
    assert_ne!(observed.token, previous.token);
    assert_eq!(observed.snapshot, original);
    let preparation = store.prepare_backup(generation).unwrap();
    let backup = preparation.backup.unwrap();
    assert_eq!(backup, observed);
    assert_eq!(
        store.restore_backup(&preparation.token).unwrap_err().code,
        ErrorCode::BackupChanged
    );
    assert_eq!(
        other.save(Some(generation), b"current primary").unwrap(),
        current
    );
    assert_eq!(store.read_backup().unwrap(), observed);

    // The nested token binds the live original selection, not the temporary copy
    // used to capture its payload during preparation.
    let restored = store.restore_backup(&backup.token).unwrap();
    assert_eq!(restored.payload, original.payload);
    assert_ne!(restored.generation, original.generation);
    assert_ne!(restored.generation, current.generation);
    assert_eq!(
        store.load().unwrap(),
        Snapshot::Initialized(restored.clone())
    );
    assert_ne!(primary_path(root), primary);
    assert_eq!(fs::read(&primary).unwrap(), raw);
    assert_eq!(fs::read(&path).unwrap(), checkpoint_bytes);
    assert_eq!(
        other
            .save(Some(generation), b"stale edit")
            .unwrap_err()
            .code,
        ErrorCode::Conflict
    );
}

#[test]
fn replaced_backup_type_is_refused_without_overwriting_retained_bytes() {
    let fixture = tempfile::tempdir().unwrap();
    let store = open(fixture.path());
    let original = store.save(None, b"original backup").unwrap();
    checkpoint(&store, original.generation.as_str());
    let current = store
        .save(Some(original.generation.as_str()), b"current primary")
        .unwrap();
    let generation = current.generation.as_str();
    let preparation = store.prepare_backup(generation).unwrap();
    let path = backup_path(fixture.path());
    let raw = fs::read(&path).unwrap();
    let retained = fixture.path().join("retained.snapshot");
    fs::rename(&path, &retained).unwrap();
    fs::create_dir(&path).unwrap();
    assert_eq!(
        store
            .create_backup(generation, &preparation.token)
            .unwrap_err()
            .code,
        ErrorCode::InvalidStoredData
    );
    assert!(path.is_dir());
    assert_eq!(fs::read(retained).unwrap(), raw);
    assert_eq!(
        store.load().unwrap(),
        Snapshot::Initialized(current.clone())
    );
}

#[cfg(unix)]
#[test]
fn byte_identical_link_target_cannot_bypass_backup_revision_checks() {
    use std::os::unix::fs::symlink;
    let fixture = tempfile::tempdir().unwrap();
    let store = open(fixture.path());
    let original = store.save(None, b"original backup").unwrap();
    checkpoint(&store, original.generation.as_str());
    let current = store
        .save(Some(original.generation.as_str()), b"current primary")
        .unwrap();
    let generation = current.generation.as_str();
    let preparation = store.prepare_backup(generation).unwrap();
    let path = backup_path(fixture.path());
    let target = fixture.path().join("unmanaged.snapshot");
    let raw = fs::read(&path).unwrap();
    fs::rename(&path, &target).unwrap();
    symlink(&target, &path).unwrap();
    assert_eq!(
        store
            .create_backup(generation, &preparation.token)
            .unwrap_err()
            .code,
        ErrorCode::InvalidStoredData
    );
    assert!(path.is_symlink());
    assert_eq!(fs::read(target).unwrap(), raw);
    assert_eq!(
        store.load().unwrap(),
        Snapshot::Initialized(current.clone())
    );
}

#[cfg(feature = "legacy-sqlite")]
#[test]
fn legacy_no_op_requires_unchanged_raw_backup_even_when_payload_and_generation_match() {
    let fixture = tempfile::tempdir().unwrap();
    let root = fixture.path();
    let primary = legacy_primary(root, b"same bytes");
    let path = legacy_backup_path(root);
    fs::create_dir(path.parent().unwrap()).unwrap();
    fs::copy(primary, &path).unwrap();
    let store = open(root);
    let Snapshot::Initialized(current) = store.load().unwrap() else {
        panic!("expected initialized store");
    };
    let generation = current.generation.as_str();
    let preparation = store.prepare_backup(generation).unwrap();
    assert_eq!(preparation.backup.unwrap().snapshot, current);
    Connection::open(&path)
        .unwrap()
        .execute_batch("PRAGMA user_version=99")
        .unwrap();
    let raw = fs::read(&path).unwrap();
    assert_eq!(
        store
            .create_backup(generation, &preparation.token)
            .unwrap_err()
            .code,
        ErrorCode::BackupChanged
    );
    assert_eq!(fs::read(path).unwrap(), raw);
}

#[test]
fn exact_byte_replacement_is_same_opaque_revision() {
    let fixture = tempfile::tempdir().unwrap();
    let store = open(fixture.path());
    let first = store.save(None, b"reviewed").unwrap();
    checkpoint(&store, first.generation.as_str());
    let current = store
        .save(Some(first.generation.as_str()), b"current")
        .unwrap();
    let generation = current.generation.as_str();
    let preparation = store.prepare_backup(generation).unwrap();
    let path = backup_path(fixture.path());
    let raw = fs::read(&path).unwrap();
    fs::remove_file(&path).unwrap();
    fs::write(&path, raw).unwrap();
    assert_eq!(
        store
            .create_backup(generation, &preparation.token)
            .unwrap()
            .snapshot,
        current
    );
}

#[test]
fn successful_rotation_retires_old_review_but_retains_restore_separation() {
    let fixture = tempfile::tempdir().unwrap();
    let store = open(fixture.path());
    let first = store.save(None, b"old").unwrap();
    checkpoint(&store, first.generation.as_str());
    let current = store
        .save(Some(first.generation.as_str()), b"current")
        .unwrap();
    let generation = current.generation.as_str();
    let preparation = store.prepare_backup(generation).unwrap();
    let previous = preparation.backup.unwrap();
    let rotated = store.create_backup(generation, &preparation.token).unwrap();
    assert_eq!(rotated.snapshot, current);
    assert_eq!(
        store
            .create_backup(generation, &preparation.token)
            .unwrap_err()
            .code,
        ErrorCode::BackupChanged
    );
    assert_eq!(
        store.restore_backup(&previous.token).unwrap_err().code,
        ErrorCode::BackupChanged
    );
    assert_ne!(rotated.token, preparation.token);
    assert_eq!(store.read_backup().unwrap(), rotated);
    assert_eq!(
        store.load().unwrap(),
        Snapshot::Initialized(current.clone())
    );
}

#[test]
fn uninitialized_preparation_and_wrong_tokens_do_not_create_backup_files() {
    let fixture = tempfile::tempdir().unwrap();
    let store = open(fixture.path());
    assert_eq!(
        store.prepare_backup("unknown").unwrap_err().code,
        ErrorCode::NotInitialized
    );
    assert_eq!(
        store.create_backup("unknown", "wrong").unwrap_err().code,
        ErrorCode::BackupChanged
    );
    assert!(!fixture.path().join(BACKUPS).exists());
    assert!(!fixture.path().join(BACKUP_SELECTOR).exists());
}
