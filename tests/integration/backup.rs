use crate::*;

#[test]
fn a_backup_is_overwritten_in_place() {
    let (store, mut generation) = Fixture::saved(b"0");
    store.replace_backup(&generation).unwrap();
    let path = store.backup();
    for payload in [b"1", b"2", b"3"] {
        generation = store.save(Some(&generation), payload).unwrap();
        store
            .back_up(&generation, |_| -> Result<_, Error> {
                panic!("this store already accepted its own backup")
            })
            .unwrap();
        assert_eq!(store.backup_payload(), payload);
        assert_eq!(entries(store.path(BACKUPS)), std::slice::from_ref(&path));
    }
    let review = store.review_backup().unwrap();
    assert_eq!(review.generation(), Some(&generation));
}

#[test]
fn an_unfamiliar_backup_is_reviewed_until_it_may_be_replaced() {
    let (store, _) = Fixture::backed_up(b"\0 not the host's format", b"current");
    let other = store.reopen();
    let generation = other.load().unwrap().unwrap().generation;
    let bytes = fs::read(store.backup()).unwrap();

    #[derive(Debug)]
    struct Rejected;
    impl From<Error> for Rejected {
        fn from(error: Error) -> Self {
            panic!("{error:?}")
        }
    }
    for _ in 0..2 {
        other
            .back_up(&generation, |existing| {
                assert_eq!(existing.payload, b"\0 not the host's format");
                Err(Rejected)
            })
            .unwrap_err();
    }
    assert_eq!(fs::read(store.backup()).unwrap(), bytes);
    let mut reviews = 0;
    for _ in 0..2 {
        other
            .back_up(&generation, |_| {
                reviews += 1;
                Ok::<_, Error>(BackupAction::Replace)
            })
            .unwrap();
    }
    assert_eq!(reviews, 1);
    assert_eq!(store.backup_payload(), b"current");
}

#[test]
fn a_retained_backup_stays_available() {
    let (store, _) = Fixture::backed_up(b"previous", b"current");
    let other = store.reopen();
    let generation = other.load().unwrap().unwrap().generation;
    let previous = store.backup();
    let bytes = fs::read(&previous).unwrap();
    other
        .back_up(&generation, |_| Ok::<_, Error>(BackupAction::Retain))
        .unwrap();
    assert_eq!(store.backup_payload(), b"current");
    assert_ne!(store.backup(), previous);
    assert_eq!(fs::read(previous).unwrap(), bytes);
    assert_eq!(entries(store.path(BACKUPS)).len(), 2);
}

#[test]
fn a_backup_needs_the_accepted_generation() {
    let store = Fixture::new();
    let (other, first) = Fixture::saved(b"first");
    assert_eq!(
        kind(store.replace_backup(&first)),
        ErrorKind::NotInitialized
    );
    assert_eq!(kind(store.review_backup()), ErrorKind::BackupNotFound);
    assert!(!store.path(BACKUPS).exists());

    other.save(Some(&first), b"second").unwrap();
    assert_eq!(kind(other.replace_backup(&first)), ErrorKind::Conflict);
    assert_eq!(kind(other.rebuild_backup(&first)), ErrorKind::Conflict);
    assert!(!other.path(BACKUPS).exists());
}

#[test]
fn a_damaged_primary_is_never_backed_up() {
    let (store, generation) = Fixture::backed_up(b"backup", b"current");
    let mut bytes = fs::read(store.primary()).unwrap();
    *bytes.last_mut().unwrap() ^= 1;
    fs::write(store.primary(), bytes).unwrap();
    for result in [
        store.replace_backup(&generation),
        store.rebuild_backup(&generation),
    ] {
        let error = result.unwrap_err();
        assert_eq!(error.kind(), ErrorKind::Damaged);
        assert_preserved(&error, &store.primary());
    }
    assert_eq!(store.backup_payload(), b"backup");
}

/// Change the files while the host reviews the existing backup.
#[track_caller]
fn assert_change_is_noticed(action: BackupAction, change: impl FnOnce(&Fixture)) {
    let (store, _) = Fixture::backed_up(b"backup", b"current");
    let other = store.reopen();
    let generation = other.load().unwrap().unwrap().generation;
    let result = other.back_up(&generation, |_| {
        change(&store);
        Ok::<_, Error>(action)
    });
    assert!(matches!(
        kind(result),
        ErrorKind::Changed | ErrorKind::Damaged
    ));
}

#[test]
fn changes_during_the_review_stop_the_backup() {
    for action in [BackupAction::Replace, BackupAction::Retain] {
        assert_change_is_noticed(action, |store| {
            let generation = store.load().unwrap().unwrap().generation;
            store.save(Some(&generation), b"newer").unwrap();
        });
        assert_change_is_noticed(action, |store| {
            let generation = store.load().unwrap().unwrap().generation;
            store.replace_backup(&generation).unwrap();
        });
        assert_change_is_noticed(action, |store| fs::remove_file(store.backup()).unwrap());
        assert_change_is_noticed(action, |store| {
            fs::write(store.backup(), b"rival").unwrap();
        });
        assert_change_is_noticed(action, |store| {
            fs::write(store.path(BACKUP_SELECTOR), b"rival").unwrap();
        });
        assert_change_is_noticed(action, |store| {
            let backup = store.backup();
            fs::remove_file(&backup).unwrap();
            fs::create_dir(backup).unwrap();
        });
        for suffix in SIDECARS {
            assert_change_is_noticed(action, |store| {
                fs::write(sidecar(&store.backup(), suffix), b"rival").unwrap();
            });
            assert_change_is_noticed(action, |store| {
                fs::write(sidecar(&store.primary(), suffix), b"rival").unwrap();
            });
        }
        #[cfg(unix)]
        assert_change_is_noticed(action, |store| {
            let moved = store.path("moved");
            fs::rename(store.backup(), &moved).unwrap();
            std::os::unix::fs::symlink(moved, store.backup()).unwrap();
        });
    }
}

#[test]
fn identical_bytes_written_again_are_not_a_change() {
    let (store, _) = Fixture::backed_up(b"backup", b"current");
    let other = store.reopen();
    let generation = other.load().unwrap().unwrap().generation;
    other
        .back_up(&generation, |_| {
            let bytes = fs::read(store.backup()).unwrap();
            fs::remove_file(store.backup()).unwrap();
            fs::write(store.backup(), bytes).unwrap();
            Ok::<_, Error>(BackupAction::Replace)
        })
        .unwrap();
    assert_eq!(store.backup_payload(), b"current");
}

#[test]
fn a_damaged_backup_is_kept_next_to_the_new_one() {
    for suffix in ["", "-journal", "-wal", "-shm"] {
        for rebuild in [false, true] {
            let (store, generation) = Fixture::backed_up(b"backup", b"current");
            let previous = store.backup();
            fs::write(sidecar(&previous, suffix), b"damage").unwrap();
            let before = contents(&store.path(BACKUPS));
            let error = store.review_backup().unwrap_err();
            assert_eq!(error.kind(), ErrorKind::Damaged);
            assert_preserved(&error, &sidecar(&previous, suffix));
            assert_preserved(&error, &previous);

            if rebuild {
                store.rebuild_backup(&generation).unwrap();
            } else {
                store
                    .back_up(&generation, |_| -> Result<_, Error> {
                        panic!("a damaged backup cannot be reviewed")
                    })
                    .unwrap();
            }
            assert_eq!(store.backup_payload(), b"current");
            assert_ne!(store.backup(), previous);
            let after = contents(&store.path(BACKUPS));
            assert!(before.iter().all(|file| after.contains(file)));
        }
    }
}

#[test]
fn a_damaged_backup_selector_is_copied_before_it_is_replaced() {
    let (store, generation) = Fixture::backed_up(b"backup", b"current");
    let previous = store.backup();
    let bytes = fs::read(&previous).unwrap();
    fs::write(store.path(BACKUP_SELECTOR), b"damaged").unwrap();

    fs::write(store.path("Recovery"), b"obstacle").unwrap();
    assert_eq!(kind(store.rebuild_backup(&generation)), ErrorKind::Damaged);
    assert_eq!(store.selected(BACKUP_SELECTOR), "damaged");
    fs::remove_file(store.path("Recovery")).unwrap();

    store.rebuild_backup(&generation).unwrap();
    assert_eq!(store.backup_payload(), b"current");
    assert_eq!(fs::read(previous).unwrap(), bytes);
    let copies = contents(&store.path("Recovery"));
    assert!(
        copies
            .iter()
            .any(|(path, bytes)| { path.ends_with(BACKUP_SELECTOR) && bytes == b"damaged" })
    );
}

#[test]
fn an_unselected_backup_is_not_adopted() {
    let (store, generation) = Fixture::backed_up(b"backup", b"current");
    let previous = store.backup();
    let bytes = fs::read(&previous).unwrap();
    fs::remove_file(store.path(BACKUP_SELECTOR)).unwrap();
    fs::create_dir(store.path(BACKUPS).join("notes")).unwrap();
    fs::write(store.path(BACKUPS).join("other.snapshot"), b"other").unwrap();
    assert_eq!(kind(store.review_backup()), ErrorKind::Damaged);
    store.rebuild_backup(&generation).unwrap();
    assert_eq!(store.backup_payload(), b"current");
    assert_eq!(fs::read(previous).unwrap(), bytes);
    assert_eq!(
        fs::read(store.path(BACKUPS).join("other.snapshot")).unwrap(),
        b"other"
    );
}

#[test]
fn a_backup_of_another_owner_or_version_is_never_superseded() {
    let (store, generation) = Fixture::backed_up(b"backup", b"current");
    let backup = store.backup();

    let directory = tempfile::tempdir().unwrap();
    let foreign = Store::open(Options::new(directory.path(), "com.example.other")).unwrap();
    foreign.save(None, b"foreign").unwrap();
    let foreign = contents(&directory.path().join(GENERATIONS)).remove(0).1;
    let mut newer = fs::read(&backup).unwrap();
    newer[8] += 1;
    for (bytes, expected) in [
        (foreign, ErrorKind::OwnerMismatch),
        (newer, ErrorKind::UnsupportedVersion),
    ] {
        fs::write(&backup, &bytes).unwrap();
        assert_eq!(kind(store.replace_backup(&generation)), expected);
        assert_eq!(kind(store.rebuild_backup(&generation)), expected);
        assert_eq!(store.backup(), backup);
        assert_eq!(contents(&store.path(BACKUPS)), [(backup.clone(), bytes)]);
    }
}
