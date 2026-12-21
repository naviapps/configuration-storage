use super::*;
use std::cell::RefCell;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Phase {
    BeforeOwnedLock,
    BeforeSaveRevalidation,
    PreparationAdmitted,
    RotationAdmitted,
    CapturePathResolved,
    RotationCaptured,
    BeforeRotationPublication,
    BackupPublished,
    ReconstructionAdmitted,
    ReconstructionMarkerCaptured,
    RestoreAdmitted,
    RestoreSelectorCaptured,
    FreshBackupStaged,
    FreshGenerationStaged,
    BeforeInitialSelectorPublication,
    BeforeNativeOwnerPublication,
    ReadBackupCaptured,
}

type PhaseHook = Box<dyn FnMut(Phase)>;
thread_local! {
    static PHASE_HOOK: RefCell<Option<PhaseHook>> = RefCell::new(None);
}

pub(super) fn phase(phase: Phase) {
    PHASE_HOOK.with(|hook| {
        if let Some(hook) = hook.borrow_mut().as_mut() {
            hook(phase);
        }
    });
}

struct ClearPhaseHook;
impl Drop for ClearPhaseHook {
    fn drop(&mut self) {
        PHASE_HOOK.with(|hook| *hook.borrow_mut() = None);
    }
}

fn open_store(directory: impl Into<PathBuf>, owner: &str) -> ConfigurationStore {
    ConfigurationStore::open(Configuration {
        directory: directory.into(),
        owner: owner.into(),
        maximum_payload_bytes: 1024,
    })
    .unwrap()
}

#[cfg(feature = "legacy-sqlite")]
fn open_legacy_store(
    directory: &Path,
    owner: &str,
    payload: &[u8],
) -> (ConfigurationStore, InitializedSnapshot) {
    let layout = Layout::Legacy;
    fs::write(directory.join(OWNER_MARKER), owner).unwrap();
    let store = open_store(directory, owner);
    let generations = store.root().join(layout.generations());
    fs::create_dir(&generations).unwrap();
    let id = Uuid::new_v4().to_string();
    let path = generations.join(layout.snapshot_filename(&id));
    let nonce = Uuid::new_v4().to_string();
    crate::legacy_fixture::create(&path, owner, &nonce, payload)
        .close()
        .unwrap();
    let generation = crate::snapshot::editing_generation(
        owner,
        &nonce,
        crate::legacy_fixture::checksum(payload),
    );
    fs::write(store.root().join(layout.active_generation()), id).unwrap();
    (store, InitializedSnapshot::new(generation, payload))
}

fn backup_path(store: &ConfigurationStore) -> Result<PathBuf, Failure> {
    store.backup_path_at(store.root(), store.backup_revision()?.backup_layout)
}

#[test]
fn conditional_load_verifies_every_chunk_and_preserves_damaged_bytes() {
    let directory = tempfile::tempdir().unwrap();
    let store = ConfigurationStore::open(Configuration {
        directory: directory.path().to_owned(),
        owner: "example.conditional-load".into(),
        maximum_payload_bytes: 128 * 1024,
    })
    .unwrap();
    assert_eq!(
        store.load_if_changed("previous").unwrap(),
        Some(Snapshot::Uninitialized)
    );
    let empty = store.save(None, b"").unwrap();
    assert_eq!(store.load_if_changed(&empty.generation).unwrap(), None);
    assert_eq!(
        store.load_if_changed("previous").unwrap(),
        Some(Snapshot::Initialized(empty.clone()))
    );

    let mut payload = vec![0xff; 64 * 1024 + 1];
    payload[0] = 0;
    let current = store.save(Some(&empty.generation), &payload).unwrap();
    assert_eq!(
        store.load_if_changed(&empty.generation).unwrap(),
        Some(Snapshot::Initialized(current.clone()))
    );
    assert_eq!(store.load_if_changed(&current.generation).unwrap(), None);

    let path = store.selected(Layout::Native).unwrap().unwrap();
    let mut damaged = fs::read(&path).unwrap();
    *damaged.last_mut().unwrap() ^= 1;
    fs::write(&path, &damaged).unwrap();
    for generation in [&current.generation, &empty.generation] {
        let failure = store.load_if_changed(generation).unwrap_err();
        assert_eq!(failure.code, ErrorCode::InvalidStoredData);
        let recovery = failure.recovery_directory.unwrap();
        assert_eq!(
            fs::read(recovery.join(path.file_name().unwrap())).unwrap(),
            damaged
        );
    }
    assert_eq!(fs::read(&path).unwrap(), damaged);
}

#[test]
fn save_compares_all_chunks_and_preserves_damage_after_a_mismatch() {
    let directory = tempfile::tempdir().unwrap();
    let store = ConfigurationStore::open(Configuration {
        directory: directory.path().to_owned(),
        owner: "example.save-comparison".into(),
        maximum_payload_bytes: 128 * 1024,
    })
    .unwrap();
    let mut draft = vec![0; 64 * 1024 + 1];
    let first = store.save_generation(None, &draft).unwrap();
    assert_eq!(store.save_generation(Some(&first), &draft).unwrap(), first);

    *draft.last_mut().unwrap() = 1;
    let second = store.save_generation(Some(&first), &draft).unwrap();
    assert_ne!(second, first);
    assert_eq!(
        store.save_generation(Some(&second), &draft).unwrap(),
        second
    );

    let path = store.selected(Layout::Native).unwrap().unwrap();
    let mut damaged = fs::read(&path).unwrap();
    *damaged.last_mut().unwrap() ^= 1;
    fs::write(&path, &damaged).unwrap();
    draft[0] = 1;

    let failure = store.save_generation(Some(&first), &draft).unwrap_err();
    assert_eq!(failure.code, ErrorCode::InvalidStoredData);
    assert_eq!(fs::read(&path).unwrap(), damaged);
    let recovery = failure.recovery_directory.unwrap();
    assert_eq!(
        fs::read(recovery.join(path.file_name().unwrap())).unwrap(),
        damaged
    );
}

#[test]
fn save_preserves_corruption_that_appears_after_staging() {
    let directory = tempfile::tempdir().unwrap();
    let store = open_store(directory.path(), "example.save-revalidation");
    let generation = store.save_generation(None, b"first").unwrap();
    let layout = Layout::Native;
    let path = store.selected(layout).unwrap().unwrap();
    let selector = store.root().join(layout.active_generation());
    let selected = fs::read(&selector).unwrap();
    let mut damaged = fs::read(&path).unwrap();
    *damaged.last_mut().unwrap() ^= 1;
    let _clear = ClearPhaseHook;
    PHASE_HOOK.with(|hook| {
        let path = path.clone();
        let damaged = damaged.clone();
        *hook.borrow_mut() = Some(Box::new(move |phase| {
            if phase == Phase::BeforeSaveRevalidation {
                fs::write(&path, &damaged).unwrap();
            }
        }));
    });

    let failure = store
        .save_generation(Some(&generation), b"second")
        .unwrap_err();

    assert_eq!(failure.code, ErrorCode::InvalidStoredData);
    let recovery = failure.recovery_directory.unwrap();
    assert_eq!(
        fs::read(recovery.join(path.file_name().unwrap())).unwrap(),
        damaged
    );
    assert_eq!(fs::read(path).unwrap(), damaged);
    assert_eq!(fs::read(selector).unwrap(), selected);
}

#[cfg(feature = "legacy-sqlite")]
fn write_legacy_row(writer: &rusqlite::Connection, payload: &[u8]) {
    let nonce = Uuid::new_v4().to_string();
    let checksum = crate::snapshot::payload_digest(payload);
    writer
        .execute(
            "UPDATE store_state SET generation=?1, payload=?2, digest=?3 WHERE id=1",
            rusqlite::params![nonce, payload, checksum],
        )
        .unwrap();
}

#[cfg(feature = "legacy-sqlite")]
#[test]
fn legacy_read_and_rejected_save_leave_the_owner_untouched() {
    let directory = tempfile::tempdir().unwrap();
    let owner = "existing.tests";
    let (store, original) = open_legacy_store(directory.path(), owner, b"unchanged bytes");
    let old_path = store.selected(Layout::Legacy).unwrap().unwrap();
    let old_bytes = fs::read(&old_path).unwrap();
    let marker = store.root().join(OWNER_MARKER);

    assert_eq!(
        store.load().unwrap(),
        Snapshot::Initialized(original.clone())
    );
    let refused =
        store.save_generation_checked(Some(original.generation.as_str()), b"new bytes", || {
            Err(Failure::new(ErrorCode::Conflict))
        });
    assert_eq!(refused.unwrap_err().code, ErrorCode::Conflict);
    assert_eq!(fs::read(&marker).unwrap(), owner.as_bytes());
    assert!(
        !store
            .root()
            .join(Layout::Native.active_generation())
            .exists()
    );

    assert_eq!(
        store
            .save(Some(original.generation.as_str()), b"unchanged bytes")
            .unwrap_err()
            .code,
        ErrorCode::LegacyMigrationRequired
    );
    assert_eq!(fs::read(&marker).unwrap(), owner.as_bytes());
    store.migrate_legacy().unwrap();
    assert_eq!(fs::read(&marker).unwrap(), store.native_owner().as_bytes());
    let reopened = ConfigurationStore::open_existing(store.configuration.clone()).unwrap();
    assert_eq!(
        reopened.load().unwrap(),
        Snapshot::Initialized(original.clone())
    );
    assert_eq!(fs::read(old_path).unwrap(), old_bytes);
}

#[cfg(feature = "legacy-sqlite")]
#[test]
fn migration_reads_committed_wal_from_a_private_copy_and_fences_legacy_writes() {
    let directory = tempfile::tempdir().unwrap();
    let (store, original) =
        open_legacy_store(directory.path(), "wal.migration.tests", b"main file");
    let old_path = store.selected(Layout::Legacy).unwrap().unwrap();
    let writer = rusqlite::Connection::open(&old_path).unwrap();
    writer
        .execute_batch("PRAGMA journal_mode=WAL; PRAGMA wal_autocheckpoint=0;")
        .unwrap();
    let latest = b"committed in WAL";
    write_legacy_row(&writer, latest);
    let wal = filesystem::family_member(&old_path, "-wal");
    assert!(wal.metadata().unwrap().len() > 32);
    let raw_family = filesystem::family_fingerprint(&old_path).unwrap();
    let old_selector = store.root().join(Layout::Legacy.active_generation());
    let old_selection = fs::read(&old_selector).unwrap();
    let Snapshot::Initialized(observed) = store.load().unwrap() else {
        panic!("expected initialized store");
    };
    assert_eq!(observed.payload.as_slice(), latest.as_slice());
    assert_ne!(observed.generation, original.generation);

    store.migrate_legacy().unwrap();
    assert_eq!(store.layout().unwrap(), Layout::Native);
    assert_eq!(fs::read(&old_selector).unwrap(), old_selection);
    assert_eq!(
        filesystem::family_fingerprint(&old_path).unwrap(),
        raw_family
    );
    let reopened = ConfigurationStore::open_existing(store.configuration.clone()).unwrap();
    assert_eq!(
        reopened.load().unwrap(),
        Snapshot::Initialized(observed.clone())
    );

    // An older process whose write lease check preceded the cutover can still
    // write the obsolete SQLite path, but cannot affect native selection.
    write_legacy_row(&writer, b"old write");
    assert_eq!(
        reopened.load().unwrap(),
        Snapshot::Initialized(observed.clone())
    );
    fs::remove_file(store.root().join(Layout::Native.active_generation())).unwrap();
    assert_eq!(
        reopened.load().unwrap_err().code,
        ErrorCode::InvalidStoredData
    );
    assert_eq!(
        reopened.save(None, b"must not seed").unwrap_err().code,
        ErrorCode::InvalidStoredData
    );
}

#[cfg(feature = "legacy-sqlite")]
#[test]
fn legacy_migration_retries_at_both_publication_boundaries() {
    for interrupted in [
        Phase::BeforeNativeOwnerPublication,
        Phase::FreshBackupStaged,
    ] {
        let directory = tempfile::tempdir().unwrap();
        let (store, original) =
            open_legacy_store(directory.path(), "migration-retry.tests", b"current");
        let primary_path = store.selected(Layout::Legacy).unwrap().unwrap();
        let old_backup = store.root().join("Backups/snapshot.sqlite");
        fs::create_dir(old_backup.parent().unwrap()).unwrap();
        crate::legacy_fixture::create(
            &old_backup,
            &store.configuration.owner,
            &Uuid::new_v4().to_string(),
            b"older checkpoint",
        )
        .close()
        .unwrap();
        let checkpoint = store.read_backup().unwrap().snapshot;
        let prior_primary = fs::read(&primary_path).unwrap();
        let prior_backup = fs::read(&old_backup).unwrap();

        PHASE_HOOK.with(|hook| {
            *hook.borrow_mut() = Some(Box::new(move |phase| {
                if phase == interrupted {
                    panic!("interruption at {phase:?}");
                }
            }));
        });
        let hook = ClearPhaseHook;
        assert!(std::panic::catch_unwind(|| store.migrate_legacy()).is_err());
        drop(hook);
        assert_eq!(
            store.load().unwrap(),
            Snapshot::Initialized(original.clone())
        );
        assert!(!store.root().join(Layout::Native.active_backup()).exists());
        assert_eq!(fs::read(&primary_path).unwrap(), prior_primary);
        assert_eq!(fs::read(&old_backup).unwrap(), prior_backup);
        let staged = store.root().join(Layout::Native.backups());
        let staged = fs::read_dir(&staged).ok().map(|entries| {
            entries
                .map(|entry| entry.unwrap().path())
                .collect::<Vec<_>>()
        });
        if interrupted == Phase::BeforeNativeOwnerPublication {
            assert_eq!(store.layout().unwrap(), Layout::Legacy);
            assert!(staged.is_none());
        } else {
            assert_eq!(store.layout().unwrap(), Layout::Native);
            assert_eq!(staged.as_ref().unwrap().len(), 1);
        }

        let reopened = ConfigurationStore::open_existing(store.configuration.clone()).unwrap();
        reopened.migrate_legacy().unwrap();
        assert_eq!(
            reopened.load().unwrap(),
            Snapshot::Initialized(original.clone())
        );
        assert_eq!(reopened.read_backup().unwrap().snapshot, checkpoint);
        if let Some(staged) = staged {
            assert_eq!(backup_path(&reopened).unwrap(), staged[0]);
        }
        assert_eq!(fs::read(primary_path).unwrap(), prior_primary);
        assert_eq!(fs::read(old_backup).unwrap(), prior_backup);
    }
}

#[cfg(feature = "legacy-sqlite")]
#[test]
fn legacy_migration_checks_the_same_checkpoint_before_selection() {
    let directory = tempfile::tempdir().unwrap();
    let (store, original) = open_legacy_store(directory.path(), "migration-race.tests", b"current");
    let destination = store.root().join("Backups/snapshot.sqlite");
    fs::create_dir(destination.parent().unwrap()).unwrap();
    crate::legacy_fixture::create(
        &destination,
        &store.configuration.owner,
        &Uuid::new_v4().to_string(),
        b"old checkpoint",
    )
    .close()
    .unwrap();
    let external = destination.clone();
    PHASE_HOOK.with(|hook| {
        *hook.borrow_mut() = Some(Box::new(move |phase| {
            if phase == Phase::FreshBackupStaged {
                let writer = rusqlite::Connection::open(&external).unwrap();
                write_legacy_row(&writer, b"concurrently changed checkpoint");
            }
        }));
    });
    let hook = ClearPhaseHook;
    assert_eq!(
        store.migrate_legacy().unwrap_err().code,
        ErrorCode::BackupChanged
    );
    drop(hook);
    assert!(!store.root().join(Layout::Native.active_backup()).exists());
    assert_eq!(
        store.load().unwrap(),
        Snapshot::Initialized(original.clone())
    );
    let retained = store.read_snapshot_candidate("backup:snapshot").unwrap();
    assert_eq!(
        retained.snapshot.payload.as_slice(),
        b"concurrently changed checkpoint".as_slice()
    );
}

#[cfg(feature = "legacy-sqlite")]
#[test]
fn interrupted_migration_retries_from_the_authoritative_legacy_revision() {
    let directory = tempfile::tempdir().unwrap();
    let owner = "interrupted.upgrade.tests";
    let (store, original) = open_legacy_store(directory.path(), owner, b"original active record");
    let old_path = store.selected(Layout::Legacy).unwrap().unwrap();
    let changed_bytes = b"legacy writer completed before upgrade";
    let owner_marker = store.root().join(OWNER_MARKER);
    let staged_marker = store.root().join(Layout::Native.active_generation());
    let hook_marker = staged_marker.clone();
    PHASE_HOOK.with(|hook| {
        *hook.borrow_mut() = Some(Box::new(move |phase| {
            if phase == Phase::BeforeNativeOwnerPublication {
                assert_eq!(fs::read(&owner_marker).unwrap(), owner.as_bytes());
                assert!(hook_marker.is_file());
                let writer = rusqlite::Connection::open(&old_path).unwrap();
                write_legacy_row(&writer, changed_bytes);
            }
        }));
    });
    let clear = ClearPhaseHook;
    let interrupted = store.migrate_legacy();
    drop(clear);
    assert_eq!(interrupted.unwrap_err().code, ErrorCode::BackupChanged);
    assert_eq!(store.layout().unwrap(), Layout::Legacy);
    let abandoned_id = fs::read_to_string(&staged_marker).unwrap();
    let abandoned = store
        .root()
        .join(Layout::Native.generations())
        .join(Layout::Native.snapshot_filename(&abandoned_id));
    let abandoned_bytes = fs::read(&abandoned).unwrap();
    let reopened = ConfigurationStore::open_existing(store.configuration.clone()).unwrap();
    let Snapshot::Initialized(current) = reopened.load().unwrap() else {
        panic!("expected initialized store");
    };
    assert_eq!(current.payload.as_slice(), changed_bytes.as_slice());
    assert_ne!(current.generation, original.generation);
    reopened.migrate_legacy().unwrap();
    assert_eq!(reopened.layout().unwrap(), Layout::Native);
    assert_eq!(
        reopened.load().unwrap(),
        Snapshot::Initialized(current.clone())
    );
    assert_eq!(fs::read(abandoned).unwrap(), abandoned_bytes);
    assert_ne!(fs::read_to_string(staged_marker).unwrap(), abandoned_id);
}

#[test]
fn writer_rechecks_ownership_under_the_lease_before_running_its_precondition() {
    let directory = tempfile::tempdir().unwrap();
    let store = open_store(directory.path(), "writer.tests");
    let saved = store.save(None, b"original data").unwrap();
    let marker = store.root().join(Layout::Native.active_generation());
    let selection = fs::read(&marker).unwrap();
    let path = store.selected(Layout::Native).unwrap().unwrap();
    let original = fs::read(&path).unwrap();
    let root = store.root().to_path_buf();
    PHASE_HOOK.with(|hook| {
        *hook.borrow_mut() = Some(Box::new(move |phase| {
            if phase == Phase::BeforeOwnedLock {
                let _competing = filesystem::existing_lock(&root).unwrap();
                fs::write(root.join("store-owner"), b"new.owner").unwrap();
            }
        }));
    });
    let clear = ClearPhaseHook;
    let result = store.save_generation_checked(
        Some(saved.generation.as_str()),
        b"stale write",
        || -> Result<(), Failure> { panic!("stale owner's precondition ran") },
    );
    drop(clear);
    assert_eq!(result.unwrap_err().code, ErrorCode::OwnerMismatch);
    assert_eq!(
        fs::read(store.root().join("store-owner")).unwrap(),
        b"new.owner"
    );
    assert_eq!(fs::read(marker).unwrap(), selection);
    assert_eq!(fs::read(path).unwrap(), original);
}

#[test]
fn reconstruction_requires_a_capture_of_the_reviewed_damaged_marker() {
    let directory = tempfile::tempdir().unwrap();
    let store = open_store(directory.path(), "reconstruction.tests");
    let saved = store.save(None, b"new checkpoint contents").unwrap();
    let generation = saved.generation.as_str();
    let preparation = store.prepare_backup(generation).unwrap();
    store.create_backup(generation, &preparation.token).unwrap();
    let previous = backup_path(&store).unwrap();
    let retained = fs::read(&previous).unwrap();

    let marker = store.root().join(Layout::Native.active_backup());
    let reviewed = b"reviewed damaged marker";
    fs::write(&marker, reviewed).unwrap();
    let token = store.prepare_backup_rebuild(generation).unwrap();
    let hook_marker = marker.clone();
    PHASE_HOOK.with(|hook| {
        *hook.borrow_mut() = Some(Box::new(move |phase| match phase {
            Phase::ReconstructionAdmitted => {
                fs::write(&hook_marker, b"different damaged marker").unwrap()
            }
            Phase::ReconstructionMarkerCaptured => fs::write(&hook_marker, reviewed).unwrap(),
            _ => {}
        }))
    });
    let clear = ClearPhaseHook;
    let result = store.rebuild_backup(generation, &token);
    drop(clear);
    assert_eq!(result.unwrap_err().code, ErrorCode::BackupChanged);
    assert_eq!(fs::read(marker).unwrap(), reviewed);
    assert_eq!(fs::read(previous).unwrap(), retained);
    assert_eq!(
        fs::read_dir(store.root().join(Layout::Native.backups()))
            .unwrap()
            .count(),
        1
    );
}

#[cfg(feature = "legacy-sqlite")]
#[test]
fn reconstruction_rechecks_the_previous_checkpoint_after_staging_the_new_one() {
    for legacy in [false, true] {
        let directory = tempfile::tempdir().unwrap();
        let owner = "staged.reconstruction.tests";
        let payload = b"invalid product document";
        let (store, first) = if legacy {
            open_legacy_store(directory.path(), owner, payload)
        } else {
            let store = open_store(directory.path(), owner);
            let first = store.save(None, payload).unwrap();
            (store, first)
        };
        let generation = first.generation.as_str();
        let previous_layout = store.layout().unwrap();
        let marker = store.root().join(previous_layout.active_backup());
        let previous = if legacy {
            store.migrate_legacy().unwrap();
            crate::tests::install_legacy_checkpoint(store.root(), false)
        } else {
            let preparation = store.prepare_backup(generation).unwrap();
            store.create_backup(generation, &preparation.token).unwrap();
            backup_path(&store).unwrap()
        };
        let selection = fs::read(&marker).ok();
        let old_bytes = fs::read(&previous).unwrap();
        let sidecar = filesystem::family_member(&previous, "-journal");
        let current = store
            .save(Some(generation), b"current product document")
            .unwrap();
        let current_generation = current.generation.as_str();
        let token = store.prepare_backup_rebuild(current_generation).unwrap();

        let edited_sidecar = sidecar.clone();
        PHASE_HOOK.with(|hook| {
            *hook.borrow_mut() = Some(Box::new(move |phase| {
                if phase == Phase::FreshBackupStaged {
                    fs::write(&edited_sidecar, []).unwrap();
                }
            }));
        });
        let clear = ClearPhaseHook;
        let result = store.rebuild_backup(current_generation, &token);
        drop(clear);
        assert_eq!(
            result.unwrap_err().code,
            ErrorCode::BackupChanged,
            "legacy={legacy}"
        );
        assert_eq!(fs::read(&marker).ok(), selection);
        assert_eq!(fs::read(&previous).unwrap(), old_bytes);
        assert_eq!(fs::read(&sidecar).unwrap(), b"");
        assert_eq!(
            fs::read_dir(store.root().join(previous_layout.backups()))
                .unwrap()
                .count(),
            2
        );

        let fresh_review = store.prepare_backup_rebuild(current_generation).unwrap();
        assert_eq!(
            store
                .rebuild_backup(current_generation, &fresh_review)
                .unwrap()
                .snapshot,
            current
        );
        assert_ne!(backup_path(&store).unwrap(), previous);
        assert_eq!(fs::read(previous).unwrap(), old_bytes);
        assert_eq!(fs::read(sidecar).unwrap(), b"");
    }
}

#[test]
fn fresh_publication_rejects_valid_bytes_substituted_after_staging() {
    let root = tempfile::tempdir().unwrap();
    let store = open_store(root.path(), "staged.identity.tests");
    let layout = Layout::Native;
    let directory = store.root().join(layout.generations());
    let selector = store.root().join(layout.active_generation());
    filesystem::directory(&directory).unwrap();
    let mut digest = Sha256::new();
    let (stage, _) = native_snapshot::stage_new(
        store.root(),
        &store.configuration,
        b"checked",
        Some(&mut digest),
    )
    .unwrap();
    let (other, _) =
        native_snapshot::stage_new(store.root(), &store.configuration, b"outside", None).unwrap();
    let substituted = fs::read(&other).unwrap();
    assert_eq!(
        fs::metadata(&stage).unwrap().len(),
        substituted.len() as u64
    );
    fs::write(&stage, &substituted).unwrap();

    let result: Result<(), Failure> = ConfigurationStore::publish_fresh_snapshot(
        (stage, digest.finalize().into()),
        &directory,
        &selector,
        layout,
        ErrorCode::Conflict,
        |_| Ok(SelectorPublication::Create),
        |_, _| panic!("substituted snapshot was selected"),
    );
    assert_eq!(result.unwrap_err().code, ErrorCode::Conflict);
    assert!(!selector.exists());
    let mut candidates = fs::read_dir(directory).unwrap();
    assert_eq!(
        fs::read(candidates.next().unwrap().unwrap().path()).unwrap(),
        substituted
    );
    assert!(candidates.next().is_none());
}

#[test]
fn fresh_backup_failure_leaves_a_competing_write_at_the_reserved_path() {
    for rebuild in [false, true] {
        for mutation_phase in [Phase::FreshBackupStaged, Phase::BeforeRotationPublication] {
            check_fresh_backup_candidate_change(rebuild, mutation_phase);
        }
    }
}

fn check_fresh_backup_candidate_change(rebuild: bool, mutation_phase: Phase) {
    let directory = tempfile::tempdir().unwrap();
    let store = open_store(directory.path(), "backup.reservation.tests");
    let initial = store.save(None, b"previous checkpoint").unwrap();
    let initial_generation = initial.generation.as_str();
    let previous = if rebuild {
        let token = store.prepare_backup(initial_generation).unwrap().token;
        store.create_backup(initial_generation, &token).unwrap();
        let path = backup_path(&store).unwrap();
        let bytes = fs::read(&path).unwrap();
        Some((path, bytes))
    } else {
        None
    };
    let saved = if rebuild {
        store
            .save(Some(initial_generation), b"current checkpoint")
            .unwrap()
    } else {
        initial.clone()
    };
    let generation = saved.generation.as_str();
    let token = if rebuild {
        store.prepare_backup_rebuild(generation).unwrap()
    } else {
        store.prepare_backup(generation).unwrap().token
    };
    let backups = store.root().join(Layout::Native.backups());
    let marker = store.root().join(Layout::Native.active_backup());
    let selection = fs::read(&marker).ok();
    let staged = backups.clone();
    let previous_path = previous.as_ref().map(|(path, _)| path.clone());
    let competing = b"competing write";
    PHASE_HOOK.with(|hook| {
        *hook.borrow_mut() = Some(Box::new(move |phase| {
            if phase == mutation_phase {
                let candidate = fs::read_dir(&staged)
                    .unwrap()
                    .map(|entry| entry.unwrap().path())
                    .find(|path| previous_path.as_ref() != Some(path))
                    .unwrap();
                fs::write(candidate, competing).unwrap();
            }
        }));
    });
    let clear = ClearPhaseHook;
    let result = if rebuild {
        store.rebuild_backup(generation, &token)
    } else {
        store.create_backup(generation, &token)
    };
    drop(clear);
    assert_eq!(
        fs::read(marker).ok(),
        selection,
        "rebuild={rebuild}, mutation_phase={mutation_phase:?}, result={result:?}"
    );
    assert_eq!(result.unwrap_err().code, ErrorCode::BackupChanged);
    let retained: Vec<_> = fs::read_dir(&backups)
        .unwrap()
        .map(|entry| entry.unwrap().path())
        .filter(|path| previous.as_ref().is_none_or(|(old, _)| old != path))
        .collect();
    assert_eq!(retained.len(), 1);
    assert_eq!(fs::read(&retained[0]).unwrap(), competing);
    if let Some((path, bytes)) = previous {
        assert_eq!(fs::read(path).unwrap(), bytes);
        assert_eq!(store.read_backup().unwrap().snapshot, initial);
    }
    assert_eq!(store.load().unwrap(), Snapshot::Initialized(saved.clone()));
}

#[test]
fn first_save_cannot_replace_a_late_competing_selection() {
    let directory = tempfile::tempdir().unwrap();
    let open = |name| open_store(directory.path().join(name), "initial.selection.tests");
    let store = open("target");
    let rival = open("rival");
    let external = rival.save(None, b"competing initialization").unwrap();
    let selected = rival.selected(Layout::Native).unwrap().unwrap();
    let marker = fs::read(rival.root().join(Layout::Native.active_generation())).unwrap();
    let root = store.root().to_owned();
    let written_marker = marker.clone();
    PHASE_HOOK.with(|hook| {
        *hook.borrow_mut() = Some(Box::new(move |phase| {
            if phase == Phase::BeforeInitialSelectorPublication {
                fs::copy(
                    &selected,
                    root.join(Layout::Native.generations())
                        .join(selected.file_name().unwrap()),
                )
                .unwrap();
                fs::write(
                    root.join(Layout::Native.active_generation()),
                    &written_marker,
                )
                .unwrap();
            }
        }));
    });
    let clear = ClearPhaseHook;
    let result = store.save(None, b"uncommitted first write");
    drop(clear);
    assert_eq!(result.unwrap_err().code, ErrorCode::Conflict);
    assert_eq!(
        store.load().unwrap(),
        Snapshot::Initialized(external.clone())
    );
    assert_eq!(
        fs::read(store.root().join(Layout::Native.active_generation())).unwrap(),
        marker
    );
    assert_eq!(
        fs::read_dir(store.root().join(Layout::Native.generations()))
            .unwrap()
            .count(),
        1
    );
}

#[test]
fn first_save_does_not_seed_over_evidence_that_arrives_during_staging() {
    for (retained, expected) in [
        ("Recovery", ErrorCode::InvalidStoredData),
        (Layout::Native.backups(), ErrorCode::InvalidStoredData),
        ("-journal", ErrorCode::InvalidStoredData),
        ("", ErrorCode::Conflict),
    ] {
        let directory = tempfile::tempdir().unwrap();
        let store = open_store(directory.path(), "initial.evidence.tests");
        let root = store.root().to_owned();
        let evidence = b"competing data";
        PHASE_HOOK.with(|hook| {
            *hook.borrow_mut() = Some(Box::new(move |phase| {
                if phase == Phase::FreshGenerationStaged {
                    let file = if retained.is_empty() || retained == "-journal" {
                        let candidate = fs::read_dir(root.join(Layout::Native.generations()))
                            .unwrap()
                            .next()
                            .unwrap()
                            .unwrap();
                        filesystem::family_member(&candidate.path(), retained)
                    } else {
                        fs::create_dir(root.join(retained)).unwrap();
                        root.join(retained).join("evidence")
                    };
                    fs::write(file, evidence).unwrap();
                }
            }));
        });
        let clear = ClearPhaseHook;
        let result = store.save(None, b"uncommitted first write");
        drop(clear);
        assert_eq!(result.unwrap_err().code, expected, "{retained}");
        assert!(
            !store
                .root()
                .join(Layout::Native.active_generation())
                .exists()
        );
        assert_eq!(store.load().unwrap_err().code, ErrorCode::InvalidStoredData);
        let generations = store.root().join(Layout::Native.generations());
        if retained.is_empty() || retained == "-journal" {
            let files = fs::read_dir(&generations)
                .unwrap()
                .map(|entry| entry.unwrap().path());
            assert!(
                files
                    .into_iter()
                    .any(|file| fs::read(file).is_ok_and(|bytes| bytes == evidence))
            );
        } else {
            assert_eq!(
                fs::read(store.root().join(retained).join("evidence")).unwrap(),
                evidence
            );
            assert_eq!(fs::read_dir(generations).unwrap().count(), 0);
        }
    }
}

#[test]
fn restores_preserve_competing_writes_at_a_fresh_generation() {
    for from_backup in [false, true] {
        for (changed_suffix, change_primary) in [("", false), ("-journal", true)] {
            let directory = tempfile::tempdir().unwrap();
            let store = open_store(directory.path(), "restore.reservation.tests");
            let first = store.save(None, b"reviewed checkpoint").unwrap();
            let generation = first.generation.as_str();
            let preparation = store.prepare_backup(generation).unwrap();
            store.create_backup(generation, &preparation.token).unwrap();
            let current = store.save(Some(generation), b"stored primary").unwrap();
            let original = store.selected(Layout::Native).unwrap().unwrap();
            let original_bytes = fs::read(&original).unwrap();
            let changed_primary = b"competing older-generation write";
            let competing = b"competing fresh-generation write";
            let payload = b"reviewed portable copy";
            let directory = original.parent().unwrap().to_owned();
            let hook_original = original.clone();
            let hook_directory = directory.clone();
            let token = if from_backup {
                store.read_backup().unwrap().token
            } else {
                store.prepare_restore(payload).unwrap()
            };
            PHASE_HOOK.with(|hook| {
                *hook.borrow_mut() = Some(Box::new(move |phase| {
                    if phase == Phase::FreshGenerationStaged {
                        let candidate = fs::read_dir(&hook_directory)
                            .unwrap()
                            .map(|entry| entry.unwrap().path())
                            .find(|path| path != &hook_original)
                            .unwrap();
                        fs::write(
                            filesystem::family_member(&candidate, changed_suffix),
                            competing,
                        )
                        .unwrap();
                        if change_primary {
                            fs::write(&hook_original, changed_primary).unwrap();
                        }
                    }
                }));
            });
            let clear = ClearPhaseHook;
            let result = if from_backup {
                store.restore_backup(&token)
            } else {
                store.restore_snapshot(payload, &token)
            };
            drop(clear);
            assert_eq!(
                result.unwrap_err().code,
                if from_backup {
                    ErrorCode::BackupChanged
                } else {
                    ErrorCode::RestoreChanged
                }
            );
            assert_eq!(store.selected(Layout::Native).unwrap().unwrap(), original);
            assert_eq!(
                fs::read(&original).unwrap(),
                if change_primary {
                    changed_primary.as_slice()
                } else {
                    &original_bytes
                }
            );
            let retained = fs::read_dir(&directory)
                .unwrap()
                .map(|entry| entry.unwrap().path())
                .find(|path| {
                    path != &original && path.extension().is_some_and(|id| id == "snapshot")
                })
                .unwrap();
            let member = filesystem::family_member(&retained, changed_suffix);
            assert_eq!(fs::read(&member).unwrap(), competing);

            // Return the original primary to its reviewed bytes. A new restore
            // must retain the competing unselected generation and its sidecar.
            fs::write(&original, original_bytes).unwrap();
            assert_eq!(
                store.load().unwrap(),
                Snapshot::Initialized(current.clone())
            );
            let restored = if from_backup {
                store
                    .restore_backup(&store.read_backup().unwrap().token)
                    .unwrap()
            } else {
                store
                    .restore_snapshot(payload, &store.prepare_restore(payload).unwrap())
                    .unwrap()
            };
            assert_eq!(
                store.load().unwrap(),
                Snapshot::Initialized(restored.clone())
            );
            assert_eq!(fs::read(member).unwrap(), competing);
        }
    }
}

#[test]
fn stale_backup_restore_token_does_not_skip_the_final_raw_revision_check() {
    let directory = tempfile::tempdir().unwrap();
    let store = open_store(directory.path(), "backup.restore.recheck.tests");
    let saved = store.save(None, b"reviewed checkpoint").unwrap();
    let generation = saved.generation.as_str();
    let preparation = store.prepare_backup(generation).unwrap();
    store.create_backup(generation, &preparation.token).unwrap();
    let backup = fs::OpenOptions::new()
        .write(true)
        .open(backup_path(&store).unwrap())
        .unwrap();
    PHASE_HOOK.with(|hook| {
        *hook.borrow_mut() = Some(Box::new(move |phase| {
            if phase == Phase::ReadBackupCaptured {
                backup
                    .set_len(crate::MAXIMUM_RAW_RECOVERY_BYTES + 1)
                    .unwrap();
            }
        }));
    });

    let clear = ClearPhaseHook;
    let error = store.restore_backup("stale token").unwrap_err();
    drop(clear);
    assert_eq!(error.code, ErrorCode::RawRecoveryLimitExceeded);
    assert_eq!(store.load().unwrap(), Snapshot::Initialized(saved.clone()));
}

#[test]
fn backup_restore_rechecks_the_checkpoint_after_staging_the_new_generation() {
    for (suffix, expected) in [
        ("", ErrorCode::BackupChanged),
        ("-wal", ErrorCode::InvalidStoredData),
    ] {
        let directory = tempfile::tempdir().unwrap();
        let store = open_store(directory.path(), "staged.backup.restore.tests");
        let saved = store.save(None, b"reviewed checkpoint").unwrap();
        let generation = saved.generation.as_str();
        let preparation = store.prepare_backup(generation).unwrap();
        store.create_backup(generation, &preparation.token).unwrap();
        let current = store.save(Some(generation), b"current primary").unwrap();
        let primary = store.selected(Layout::Native).unwrap().unwrap();
        let backup = backup_path(&store).unwrap();
        let original_backup = fs::read(&backup).unwrap();
        let validated = store.read_backup().unwrap();
        let changed_path = filesystem::family_member(&backup, suffix);
        let competing = if suffix.is_empty() {
            fs::read(&primary).unwrap()
        } else {
            b"raw interrupted checkpoint write".to_vec()
        };
        let write_path = changed_path.clone();
        let bytes = competing.clone();
        PHASE_HOOK.with(|hook| {
            *hook.borrow_mut() = Some(Box::new(move |phase| {
                if phase == Phase::FreshGenerationStaged {
                    fs::write(&write_path, &bytes).unwrap();
                }
            }))
        });

        let clear = ClearPhaseHook;
        let result = store.restore_backup(&validated.token);
        drop(clear);
        let error = result.unwrap_err();
        assert_eq!(error.code, expected);
        assert_eq!(store.selected(Layout::Native).unwrap().unwrap(), primary);
        assert_eq!(
            store.load().unwrap(),
            Snapshot::Initialized(current.clone())
        );
        assert_eq!(fs::read_dir(primary.parent().unwrap()).unwrap().count(), 1);
        assert_eq!(fs::read(&changed_path).unwrap(), competing);
        if !suffix.is_empty() {
            let recovery = error.recovery_directory.unwrap();
            assert_eq!(
                fs::read(recovery.join(backup.file_name().unwrap())).unwrap(),
                original_backup
            );
            assert_eq!(
                fs::read(recovery.join(changed_path.file_name().unwrap())).unwrap(),
                competing
            );
        }
    }
}

#[test]
fn restores_require_a_capture_of_the_reviewed_primary_selector() {
    for from_backup in [false, true] {
        let directory = tempfile::tempdir().unwrap();
        let store = open_store(directory.path(), "restore.selector.tests");
        let saved = store.save(None, b"stored primary").unwrap();
        let generation = saved.generation.as_str();
        let preparation = store.prepare_backup(generation).unwrap();
        store.create_backup(generation, &preparation.token).unwrap();

        let marker = store.root().join(Layout::Native.active_generation());
        let generations = store.root().join(Layout::Native.generations());
        let previous = generations
            .join(Layout::Native.snapshot_filename(&fs::read_to_string(&marker).unwrap()));
        let previous_bytes = fs::read(&previous).unwrap();
        let reviewed = b"reviewed damaged primary selector";
        fs::write(&marker, reviewed).unwrap();
        let token = if from_backup {
            store.read_backup().unwrap().token
        } else {
            store.prepare_restore(b"validated external copy").unwrap()
        };
        let hook_marker = marker.clone();
        PHASE_HOOK.with(|hook| {
            *hook.borrow_mut() = Some(Box::new(move |phase| match phase {
                Phase::RestoreAdmitted => {
                    fs::write(&hook_marker, b"different damaged primary selector").unwrap()
                }
                Phase::RestoreSelectorCaptured => fs::write(&hook_marker, reviewed).unwrap(),
                _ => {}
            }))
        });
        let clear = ClearPhaseHook;
        let restore = || {
            if from_backup {
                store.restore_backup(&token)
            } else {
                store.restore_snapshot(b"validated external copy", &token)
            }
        };
        let result = restore();
        drop(clear);
        let changed = if from_backup {
            ErrorCode::BackupChanged
        } else {
            ErrorCode::RestoreChanged
        };
        assert_eq!(result.unwrap_err().code, changed);
        assert_eq!(fs::read(&marker).unwrap(), reviewed);
        assert_eq!(fs::read_dir(&generations).unwrap().count(), 1);

        let restored = restore().unwrap();
        assert_eq!(
            store.load().unwrap(),
            Snapshot::Initialized(restored.clone())
        );
        assert_ne!(fs::read(&marker).unwrap(), reviewed);
        assert_eq!(fs::read(previous).unwrap(), previous_bytes);
        assert!(
            fs::read_dir(store.root().join("Recovery"))
                .unwrap()
                .any(|entry| {
                    fs::read(
                        entry
                            .unwrap()
                            .path()
                            .join(Layout::Native.active_generation()),
                    )
                    .is_ok_and(|bytes| bytes == reviewed)
                })
        );
    }
}

fn invalid_selection_splice_fixture(canonical_missing: bool, prepare: bool) {
    let directory = tempfile::tempdir().unwrap();
    let store = open_store(directory.path(), "staged.rotation.tests");
    let original = store.save(None, b"only retained unreviewed B").unwrap();
    let generation = original.generation.as_str();
    let preparation = store.prepare_backup(generation).unwrap();
    store.create_backup(generation, &preparation.token).unwrap();
    let path_b = backup_path(&store).unwrap();
    let raw_b = fs::read(&path_b).unwrap();
    let current = store.save(Some(generation), b"current primary C").unwrap();
    let generation = current.generation.as_str();
    let marker = store.root().join(Layout::Native.active_backup());
    let marker_b = fs::read(&marker).unwrap();
    let invalid = canonical_missing.then(|| Uuid::new_v4().to_string().into_bytes());
    let set_invalid = |marker: &Path, invalid: &Option<Vec<u8>>| {
        if let Some(bytes) = invalid {
            fs::write(marker, bytes).unwrap();
        } else if marker.exists() {
            fs::remove_file(marker).unwrap();
        }
    };
    set_invalid(&marker, &invalid);
    let revision = store.backup_revision().unwrap();
    let token = store.backup_token(BackupPurpose::Rotate, generation, &revision);
    let hook_marker = marker.clone();
    let hook_invalid = invalid.clone();
    PHASE_HOOK.with(|hook| {
        *hook.borrow_mut() = Some(Box::new(move |phase| match phase {
            Phase::PreparationAdmitted | Phase::RotationAdmitted => {
                fs::write(&hook_marker, &marker_b).unwrap()
            }
            Phase::CapturePathResolved => {
                if let Some(bytes) = &hook_invalid {
                    fs::write(&hook_marker, bytes).unwrap();
                } else {
                    fs::remove_file(&hook_marker).unwrap();
                }
            }
            _ => {}
        }))
    });
    let clear = ClearPhaseHook;
    let error = if prepare {
        store.prepare_backup(generation).err()
    } else {
        store.create_backup(generation, &token).err()
    };
    drop(clear);
    assert!(
        fs::read(path_b).unwrap() == raw_b,
        "invalid selected A allowed unreviewed B replacement; canonical_missing={canonical_missing}"
    );
    assert_eq!(
        error.map(|error| error.code),
        Some(ErrorCode::InvalidStoredData),
        "a copied but unselected B cannot be the returned backup; canonical_missing={canonical_missing}"
    );
    assert_eq!(
        store.load().unwrap(),
        Snapshot::Initialized(current.clone())
    );
}

#[test]
fn backup_preparation_refuses_copied_b_when_mirror_selection_is_invalid() {
    for canonical_missing in [true, false] {
        invalid_selection_splice_fixture(canonical_missing, true);
    }
}

#[test]
fn reading_backup_never_returns_bytes_from_another_selection() {
    let directory = tempfile::tempdir().unwrap();
    let store = open_store(directory.path(), "read.backup.selection.tests");
    let first = store.save(None, b"first verified backup").unwrap();
    let generation = first.generation.as_str();
    let preparation = store.prepare_backup(generation).unwrap();
    store.create_backup(generation, &preparation.token).unwrap();
    let marker = store.root().join(Layout::Native.active_backup());
    let first_marker = fs::read(&marker).unwrap();
    let first_path = backup_path(&store).unwrap();
    let first_bytes = fs::read(&first_path).unwrap();

    let current = store
        .save(Some(generation), b"second verified backup")
        .unwrap();
    let generation = current.generation.as_str();
    let preparation = store.prepare_backup_rebuild(generation).unwrap();
    store.rebuild_backup(generation, &preparation).unwrap();
    let second_marker = fs::read(&marker).unwrap();
    let second_path = backup_path(&store).unwrap();
    let second_bytes = fs::read(&second_path).unwrap();
    fs::write(&marker, first_marker).unwrap();
    assert_eq!(store.read_backup().unwrap().snapshot, first);

    PHASE_HOOK.with(|hook| {
        *hook.borrow_mut() = Some(Box::new(move |phase| {
            if phase == Phase::ReadBackupCaptured {
                fs::write(&marker, &second_marker).unwrap();
            }
        }));
    });
    let clear = ClearPhaseHook;
    let result = store.read_backup();
    drop(clear);
    assert_eq!(result.unwrap_err().code, ErrorCode::BackupChanged);
    let observed = store.read_backup().unwrap();
    assert_eq!(observed.snapshot, current);
    assert_eq!(
        store.restore_backup(&observed.token).unwrap().payload,
        current.payload
    );
    assert_eq!(fs::read(first_path).unwrap(), first_bytes);
    assert_eq!(fs::read(second_path).unwrap(), second_bytes);
}

#[test]
fn backup_rotation_preserves_unselected_b_when_mirror_selection_is_invalid() {
    for canonical_missing in [true, false] {
        invalid_selection_splice_fixture(canonical_missing, false);
    }
}

#[test]
fn backup_rotation_acknowledges_only_the_published_snapshot() {
    let directory = tempfile::tempdir().unwrap();
    let store = open_store(directory.path(), "backup.readback.tests");
    let previous = store.save(None, b"previous").unwrap();
    let generation = previous.generation.as_str();
    let preparation = store.prepare_backup(generation).unwrap();
    store.create_backup(generation, &preparation.token).unwrap();
    let selected = backup_path(&store).unwrap();
    let competing_id = Uuid::new_v4().to_string();
    let competing = selected.with_file_name(Layout::Native.snapshot_filename(&competing_id));
    let previous_bytes = fs::read(&selected).unwrap();
    fs::write(&competing, &previous_bytes).unwrap();

    let current = store.save(Some(generation), b"current").unwrap();
    let generation = current.generation.as_str();
    let preparation = store.prepare_backup(generation).unwrap();
    let marker = store.root().join(Layout::Native.active_backup());
    PHASE_HOOK.with(|hook| {
        *hook.borrow_mut() = Some(Box::new(move |phase| {
            if phase == Phase::BackupPublished {
                fs::write(&marker, &competing_id).unwrap();
            }
        }));
    });
    let clear = ClearPhaseHook;
    let result = store.create_backup(generation, &preparation.token);
    drop(clear);

    assert_eq!(result.unwrap_err().code, ErrorCode::Conflict);
    assert_eq!(store.read_backup().unwrap().snapshot, previous);
    assert_eq!(fs::read(&competing).unwrap(), previous_bytes);
    assert_eq!(
        native_snapshot::read(&selected, &store.configuration)
            .unwrap()
            .into_snapshot(),
        current
    );
}

#[test]
fn checkpoint_readback_rejects_payload_with_wrong_checksum() {
    let directory = tempfile::tempdir().unwrap();
    let store = open_store(directory.path(), "checkpoint.checksum.tests");
    let saved = store.save(None, b"original payload").unwrap();
    let generation = saved.generation.as_str();
    let preparation = store.prepare_backup(generation).unwrap();

    let root = directory.path().to_owned();
    PHASE_HOOK.with(|hook| {
        *hook.borrow_mut() = Some(Box::new(move |phase| {
            if phase == Phase::BackupPublished {
                let id = fs::read_to_string(root.join(Layout::Native.active_backup())).unwrap();
                let path = root
                    .join(Layout::Native.backups())
                    .join(Layout::Native.snapshot_filename(&id));
                let mut bytes = fs::read(&path).unwrap();
                *bytes.last_mut().unwrap() ^= 0xff;
                fs::write(path, bytes).unwrap();
            }
        }));
    });
    let clear = ClearPhaseHook;
    let error = store
        .create_backup(generation, &preparation.token)
        .unwrap_err();
    drop(clear);

    assert_eq!(error.code, ErrorCode::InvalidStoredData);
    let corrupt = backup_path(&store).unwrap();
    let preserved = error
        .recovery_directory
        .unwrap()
        .join(corrupt.file_name().unwrap());
    assert_eq!(fs::read(preserved).unwrap(), fs::read(corrupt).unwrap());
    assert_eq!(store.load().unwrap(), Snapshot::Initialized(saved.clone()));
}

#[test]
fn backup_rotation_rejects_staged_destination_aba_without_overwriting_unreviewed_file() {
    for attack_phase in [Phase::RotationAdmitted, Phase::RotationCaptured] {
        for primary_equals_backup in [true, false] {
            let directory = tempfile::tempdir().unwrap();
            let store = open_store(directory.path(), "staged.rotation.tests");
            let original = store.save(None, b"reviewed backup A").unwrap();
            let generation = original.generation.as_str();
            let preparation = store.prepare_backup(generation).unwrap();
            store.create_backup(generation, &preparation.token).unwrap();
            let path_a = backup_path(&store).unwrap();
            let raw_a = fs::read(&path_a).unwrap();
            let id_b = Uuid::new_v4().to_string();
            let path_b = store
                .root()
                .join(Layout::Native.backups())
                .join(Layout::Native.snapshot_filename(&id_b));
            let payload_b = b"only retained unreviewed backup B";
            let (staged_b, _) =
                native_snapshot::stage_new(store.root(), &store.configuration, payload_b, None)
                    .unwrap();
            fs::copy(&staged_b, &path_b).unwrap();
            let raw_b = fs::read(&path_b).unwrap();
            let current = if primary_equals_backup {
                original
            } else {
                store.save(Some(generation), b"current primary C").unwrap()
            };
            let generation = current.generation.as_str();
            let preparation = store.prepare_backup(generation).unwrap();
            let marker = store.root().join(Layout::Native.active_backup());
            let marker_a = fs::read(&marker).unwrap();
            let hook_marker = marker.clone();
            let hook_marker_a = marker_a.clone();
            PHASE_HOOK.with(|hook| {
                *hook.borrow_mut() = Some(Box::new(move |phase| {
                    if phase == attack_phase {
                        fs::write(&hook_marker, id_b.as_bytes()).unwrap();
                    } else if phase == Phase::BeforeRotationPublication {
                        fs::write(&hook_marker, &hook_marker_a).unwrap();
                    }
                }))
            });
            let clear = ClearPhaseHook;
            let result = store.create_backup(generation, &preparation.token);
            drop(clear);
            // Early refusal can leave the external selector at B; the test restores
            // only that external edit before inspecting either stable database.
            fs::write(marker, marker_a).unwrap();
            assert!(
                fs::read(&path_b).unwrap() == raw_b,
                "unreviewed B was overwritten; primary_equals_backup={primary_equals_backup}"
            );
            if attack_phase == Phase::RotationAdmitted {
                assert_eq!(fs::read(&path_a).unwrap(), raw_a);
                assert_eq!(
                    result.err().map(|error| error.code),
                    Some(ErrorCode::BackupChanged)
                );
            } else {
                // A selector detour after capture cannot redirect the held target.
                // Completion writes or reuses A while leaving unreviewed B intact.
                assert_eq!(result.unwrap().snapshot, current);
                if primary_equals_backup {
                    assert_eq!(fs::read(&path_a).unwrap(), raw_a);
                }
            }
            assert_eq!(
                store.load().unwrap(),
                Snapshot::Initialized(current.clone())
            );
            assert!(!store.root().join("Recovery").exists());
        }
    }
}

#[test]
fn checkpoint_refresh_reuses_the_capture_and_reads_current_noop_metadata() {
    use std::{
        cell::Cell,
        rc::Rc,
        time::{Duration, UNIX_EPOCH},
    };

    let directory = tempfile::tempdir().unwrap();
    let store = open_store(directory.path(), "refresh.capture.tests");
    let original = store.save(None, b"current checkpoint").unwrap();
    let generation = original.generation.as_str();
    let preparation = store.prepare_backup(generation).unwrap();
    let initial = store.create_backup(generation, &preparation.token).unwrap();
    let path = backup_path(&store).unwrap();
    let raw = fs::read(&path).unwrap();
    let captures = Rc::new(Cell::new(0));
    let count = Rc::clone(&captures);
    PHASE_HOOK.with(|hook| {
        *hook.borrow_mut() = Some(Box::new(move |phase| {
            if phase == Phase::CapturePathResolved {
                count.set(count.get() + 1);
            }
        }));
    });
    let clear = ClearPhaseHook;
    let refreshed = store
        .refresh_checkpoint::<Failure>(generation, |snapshot| {
            assert_eq!(snapshot, &original);
            fs::OpenOptions::new()
                .write(true)
                .open(&path)
                .unwrap()
                .set_modified(UNIX_EPOCH + Duration::from_secs(100))
                .unwrap();
            Ok(CheckpointAction::Rotate)
        })
        .unwrap();
    drop(clear);

    assert_eq!(captures.get(), 1);
    assert_eq!(refreshed.snapshot, original);
    assert_eq!(refreshed.token, initial.token);
    assert_eq!(refreshed.modified_at, 100.0);
    assert_eq!(fs::read(&path).unwrap(), raw);
    assert_eq!(backup_path(&store).unwrap(), path);
}

#[test]
fn checkpoint_refresh_rechecks_absence_through_private_capture() {
    let directory = tempfile::tempdir().unwrap();
    let store = open_store(directory.path(), "refresh.selection.tests");
    let original = store.save(None, b"current primary").unwrap();
    let generation = original.generation.as_str();
    let fallback = backup_path(&store).unwrap();
    let entry = fallback.clone();
    let mut rotation_admitted = false;
    PHASE_HOOK.with(|hook| {
        *hook.borrow_mut() = Some(Box::new(move |phase| {
            if phase == Phase::RotationAdmitted {
                rotation_admitted = true;
            } else if rotation_admitted && phase == Phase::CapturePathResolved {
                fs::create_dir_all(entry.parent().unwrap()).unwrap();
                fs::write(&entry, b"unreviewed backup").unwrap();
            }
        }));
    });
    let clear = ClearPhaseHook;
    let result = store.refresh_checkpoint::<Failure>(generation, |_| {
        panic!("No selected checkpoint needs validation")
    });
    drop(clear);

    assert_eq!(result.unwrap_err().code, ErrorCode::InvalidStoredData);
    assert_eq!(fs::read(&fallback).unwrap(), b"unreviewed backup");
    assert!(!store.root().join(Layout::Native.active_backup()).exists());
    assert_eq!(
        store.load().unwrap(),
        Snapshot::Initialized(original.clone())
    );
}

#[test]
fn backup_preparation_rejects_staged_aba_between_revision_and_capture() {
    let directory = tempfile::tempdir().unwrap();
    let store = open_store(directory.path(), "staged.rotation.tests");
    let original = store.save(None, b"reviewed backup A").unwrap();
    let generation = original.generation.as_str();
    let preparation = store.prepare_backup(generation).unwrap();
    store.create_backup(generation, &preparation.token).unwrap();
    let current = store.save(Some(generation), b"current primary").unwrap();
    let generation = current.generation.as_str();
    let revision = store.backup_revision().unwrap();
    let initial = store.backup_token(BackupPurpose::Rotate, generation, &revision);
    let path = backup_path(&store).unwrap();
    let raw_a = fs::read(&path).unwrap();

    // Deterministically model an uncooperative writer at the private phase
    // boundaries, rather than relying on concurrent timing or host callbacks.
    let payload_b = b"unreviewed backup B";
    let (staged_b, _) =
        native_snapshot::stage_new(store.root(), &store.configuration, payload_b, None).unwrap();
    fs::copy(&staged_b, &path).unwrap();
    let captured = store.capture_backup_locked(&revision, |_, _| ());
    fs::write(&path, &raw_a).unwrap();
    assert_eq!(
        store.backup_token(
            BackupPurpose::Rotate,
            generation,
            &store.backup_revision().unwrap()
        ),
        initial
    );
    assert_eq!(
        captured.err().map(|error| error.code),
        Some(ErrorCode::BackupChanged)
    );
    assert_eq!(fs::read(path).unwrap(), raw_a);
    assert_eq!(
        store.load().unwrap(),
        Snapshot::Initialized(current.clone())
    );
}

#[test]
fn backup_preparation_rejects_staged_marker_aba_with_two_stable_files() {
    let directory = tempfile::tempdir().unwrap();
    let store = open_store(directory.path(), "staged.rotation.tests");
    let original = store.save(None, b"reviewed backup A").unwrap();
    let generation = original.generation.as_str();
    let preparation = store.prepare_backup(generation).unwrap();
    store.create_backup(generation, &preparation.token).unwrap();
    let current = store
        .save(Some(generation), b"unreviewed backup B")
        .unwrap();
    let id_b = Uuid::new_v4().to_string();
    let path_b = store
        .root()
        .join(Layout::Native.backups())
        .join(Layout::Native.snapshot_filename(&id_b));
    fs::copy(store.selected(Layout::Native).unwrap().unwrap(), &path_b).unwrap();
    let marker = store.root().join(Layout::Native.active_backup());
    let marker_a = fs::read(&marker).unwrap();
    let path_a = backup_path(&store).unwrap();
    let raw_a = fs::read(&path_a).unwrap();
    let raw_b = fs::read(&path_b).unwrap();
    let revision = store.backup_revision().unwrap();

    fs::write(&marker, id_b.as_bytes()).unwrap();
    let captured = store.capture_backup_locked(&revision, |_, _| ());
    fs::write(&marker, marker_a).unwrap();
    assert!(store.backup_revision().unwrap() == revision);
    assert_eq!(
        captured.err().map(|error| error.code),
        Some(ErrorCode::BackupChanged)
    );
    assert_eq!(fs::read(path_a).unwrap(), raw_a);
    assert_eq!(fs::read(path_b).unwrap(), raw_b);
    assert_eq!(
        store.load().unwrap(),
        Snapshot::Initialized(current.clone())
    );
}

#[cfg(feature = "legacy-sqlite")]
#[test]
fn backup_preparation_rejects_staged_legacy_presence_aba() {
    for initially_present in [true, false] {
        let directory = tempfile::tempdir().unwrap();
        let (store, original) = open_legacy_store(
            directory.path(),
            "staged.rotation.tests",
            b"reviewed primary",
        );
        let path = crate::tests::install_legacy_checkpoint(store.root(), false);
        let raw = fs::read(&path).unwrap();
        if !initially_present {
            fs::remove_file(&path).unwrap();
        }
        let revision = store.backup_revision().unwrap();
        if initially_present {
            fs::remove_file(&path).unwrap();
        } else {
            fs::write(&path, &raw).unwrap();
        }
        let captured = store.capture_backup_locked(&revision, |_, _| ());
        if initially_present {
            fs::write(&path, &raw).unwrap();
        } else {
            fs::remove_file(&path).unwrap();
        }
        assert!(store.backup_revision().unwrap() == revision);
        assert_eq!(
            captured.err().map(|error| error.code),
            Some(ErrorCode::BackupChanged)
        );
        assert_eq!(
            store.load().unwrap(),
            Snapshot::Initialized(original.clone())
        );
    }
}
