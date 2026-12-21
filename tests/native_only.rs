#![cfg(not(feature = "legacy-sqlite"))]

use configuration_storage::{
    CheckpointAction, Configuration, ConfigurationStore, ErrorCode, Failure, Snapshot,
    SnapshotCandidateSource,
};
use std::{fs, path::Path};

const OWNER: &str = "native-only.tests";
const LEGACY_ID: &str = "32fe54b4-8f62-46ca-9012-07f11ec9483d";

fn configuration(root: &Path) -> Configuration {
    Configuration {
        directory: root.to_owned(),
        owner: OWNER.into(),
        maximum_payload_bytes: 4096,
    }
}

fn requires_migration<T>(result: Result<T, Failure>) {
    let error = result.err().expect("expected migration failure");
    assert_eq!(error.code, ErrorCode::LegacyMigrationRequired);
    assert!(error.recovery_directory.is_none());
}

#[test]
fn legacy_owner_refuses_both_admission_modes_without_touching_the_root() {
    let directory = tempfile::tempdir().unwrap();
    let root = directory.path();
    let store = ConfigurationStore::open(configuration(root)).unwrap();
    let previously_valid_restore = store.prepare_restore(b"reviewed restore").unwrap();
    let owner = root.join("store-owner");
    let lock = root.join("store.lock");
    fs::write(&owner, OWNER).unwrap();
    fs::remove_file(&lock).unwrap();

    requires_migration(ConfigurationStore::open(configuration(root)));
    requires_migration(ConfigurationStore::open_existing(configuration(root)));
    requires_migration(store.load());
    requires_migration(store.load_if_changed("previous"));
    requires_migration(store.save(None, b"seed"));
    requires_migration(store.prepare_restore(b"reviewed restore"));
    requires_migration(store.restore_snapshot(b"reviewed restore", &previously_valid_restore));
    assert!(!lock.exists());

    fs::write(&lock, []).unwrap();
    let primary = root.join("Generations");
    fs::create_dir(&primary).unwrap();
    let old_selection = root.join("active-generation");
    fs::write(&old_selection, LEGACY_ID).unwrap();
    let old_primary = primary.join(format!("{LEGACY_ID}.sqlite"));
    fs::write(&old_primary, b"unchanged legacy bytes").unwrap();

    requires_migration(ConfigurationStore::open(configuration(root)));
    requires_migration(ConfigurationStore::open_existing(configuration(root)));
    requires_migration(store.load());
    assert_eq!(fs::read(&owner).unwrap(), OWNER.as_bytes());
    assert_eq!(fs::read(&old_selection).unwrap(), LEGACY_ID.as_bytes());
    assert_eq!(fs::read(&old_primary).unwrap(), b"unchanged legacy bytes");
    assert!(!root.join("GenerationsV2").exists());
    assert!(!root.join("Recovery").exists());
}

#[test]
fn selected_legacy_checkpoint_is_reported_and_never_superseded() {
    let directory = tempfile::tempdir().unwrap();
    let root = directory.path();
    let store = ConfigurationStore::open(configuration(root)).unwrap();
    let saved = store.save(None, b"native bytes").unwrap();
    let generation = saved.generation.as_str();
    let rotate_token = store.prepare_backup(generation).unwrap().token;
    let rebuild_token = store.prepare_backup_rebuild(generation).unwrap();
    let checkpoints = root.join("Backups");
    fs::create_dir(&checkpoints).unwrap();
    let old_checkpoint = checkpoints.join("snapshot.sqlite");
    let old_journal = checkpoints.join("snapshot.sqlite-journal");
    fs::write(&old_checkpoint, b"unchecked legacy bytes").unwrap();
    fs::write(&old_journal, b"unchecked legacy journal").unwrap();

    assert_eq!(store.load().unwrap(), Snapshot::Initialized(saved.clone()));
    assert_eq!(store.load_if_changed(generation).unwrap(), None);
    assert_eq!(
        store.load_if_changed("previous").unwrap(),
        Some(Snapshot::Initialized(saved.clone()))
    );
    let candidates = store.list_snapshot_candidates(16, None, None).unwrap();
    let native = candidates
        .candidates
        .iter()
        .find(|candidate| candidate.source == SnapshotCandidateSource::Generation)
        .unwrap();
    let legacy = candidates
        .candidates
        .iter()
        .find(|candidate| candidate.source == SnapshotCandidateSource::Backup)
        .unwrap();
    assert_eq!(
        store.read_snapshot_candidate(&native.id).unwrap().snapshot,
        saved
    );
    assert!(legacy.is_selected.unwrap());
    requires_migration(store.read_snapshot_candidate(&legacy.id));
    requires_migration(store.read_backup());
    requires_migration(store.restore_backup("unverified token"));
    requires_migration(store.prepare_backup(generation));
    requires_migration(store.create_backup(generation, &rotate_token));
    requires_migration(store.prepare_backup_rebuild(generation));
    requires_migration(store.rebuild_backup(generation, &rebuild_token));
    requires_migration(store.refresh_checkpoint(
        generation,
        |_| -> Result<CheckpointAction, Failure> {
            panic!("unverified checkpoint must never reach the host callback")
        },
    ));
    let updated = store.save(Some(generation), b"native edit").unwrap();
    assert_eq!(
        store.load().unwrap(),
        Snapshot::Initialized(updated.clone())
    );
    let current = store.read_snapshot_candidate(&native.id).unwrap();
    let review = store
        .prepare_snapshot_candidate_restore(
            &native.id,
            current.snapshot.generation.as_str(),
            current.modified_at,
        )
        .unwrap();
    let restored = store
        .restore_snapshot(&review.payload, &review.token)
        .unwrap();
    assert_eq!(restored.payload, updated.payload);
    assert_ne!(restored.generation, updated.generation);
    assert_eq!(
        fs::read(&old_checkpoint).unwrap(),
        b"unchecked legacy bytes"
    );
    assert_eq!(fs::read(&old_journal).unwrap(), b"unchecked legacy journal");
    assert!(!root.join("BackupsV2").exists());
    requires_migration(store.read_backup());
}

#[test]
fn uninitialized_native_root_cannot_seed_over_orphaned_legacy_files() {
    let directory = tempfile::tempdir().unwrap();
    let root = directory.path();
    let store = ConfigurationStore::open(configuration(root)).unwrap();
    for directory in ["Generations", "Backups"] {
        let retained = root.join(directory);
        fs::create_dir(&retained).unwrap();
        let candidate = retained.join(format!("{LEGACY_ID}.sqlite"));
        fs::write(&candidate, b"retained legacy data").unwrap();
        for result in [
            store.load().map(|_| ()),
            store.save(None, b"seed").map(|_| ()),
        ] {
            assert_eq!(result.unwrap_err().code, ErrorCode::InvalidStoredData);
        }
        assert_eq!(fs::read(&candidate).unwrap(), b"retained legacy data");
        fs::remove_dir_all(retained).unwrap();
    }
    assert!(!root.join("active-generation-v2").exists());
    assert!(!root.join("GenerationsV2").exists());
}
