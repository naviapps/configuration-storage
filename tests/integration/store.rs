use crate::*;
use configuration_storage::{MAX_PAYLOAD_BYTES, Snapshot};

#[test]
fn an_empty_payload_differs_from_an_empty_store() {
    let store = Fixture::new();
    assert_eq!(store.load().unwrap(), None);
    let generation = store.save(None, b"").unwrap();
    let expected = Snapshot {
        generation,
        payload: Vec::new(),
    };
    assert_eq!(store.load().unwrap(), Some(expected.clone()));
    assert_eq!(store.reopen().load().unwrap(), Some(expected));
}

#[test]
fn a_save_must_name_the_current_generation() {
    let (store, first) = Fixture::saved(b"first");
    assert_eq!(kind(store.save(None, b"other")), ErrorKind::Conflict);
    let second = store.reopen().save(Some(&first), b"second").unwrap();
    assert_eq!(store.payload(), b"second");
    assert_eq!(
        kind(store.save(Some(&first), b"stale")),
        ErrorKind::Conflict
    );
    assert_eq!(store.save(Some(&second), b"second").unwrap(), second);
    let third = store.save(Some(&second), b"first").unwrap();
    assert_ne!(third, first);
}

#[test]
fn load_if_changed_verifies_even_an_unchanged_payload() {
    let store = Fixture::new();
    let (other, generation) = Fixture::saved(b"payload");
    assert_eq!(
        kind(store.load_if_changed(&generation)),
        ErrorKind::NotInitialized
    );
    assert_eq!(other.load_if_changed(&generation).unwrap(), None);
    let next = other.save(Some(&generation), b"next").unwrap();
    let changed = other.load_if_changed(&generation).unwrap().unwrap();
    assert_eq!(changed.payload, b"next");

    let mut bytes = fs::read(other.primary()).unwrap();
    *bytes.last_mut().unwrap() ^= 1;
    fs::write(other.primary(), bytes).unwrap();
    let error = other.load_if_changed(&next).unwrap_err();
    assert_eq!(error.kind(), ErrorKind::Damaged);
    assert_preserved(&error, &other.primary());
}

#[test]
fn a_check_runs_under_the_lock_and_can_cancel_the_save() {
    #[derive(Debug, PartialEq)]
    enum Rejection {
        Host,
        Storage(ErrorKind),
    }
    impl From<Error> for Rejection {
        fn from(error: Error) -> Self {
            Self::Storage(error.kind())
        }
    }

    let store = Fixture::new();
    let other = store.reopen();
    let reject = || {
        assert_eq!(kind(other.load()), ErrorKind::Busy);
        Err(Rejection::Host)
    };
    assert_eq!(
        store.save_checked(None, b"first", reject),
        Err(Rejection::Host)
    );
    assert_eq!(store.load().unwrap(), None);
    let generation = store.save(None, b"first").unwrap();
    assert_eq!(
        store.save_checked(Some(&generation), b"second", reject),
        Err(Rejection::Host)
    );
    assert_eq!(store.payload(), b"first");
    let oversized = store.save_checked(Some(&generation), &[0; 4097], || {
        panic!("the check ran for an invalid payload")
    });
    assert_eq!(oversized, Err(Rejection::Storage(ErrorKind::InvalidInput)));
}

#[test]
fn invalid_options_are_rejected_without_touching_the_disk() {
    let directory = tempfile::tempdir().unwrap();
    let valid = options(&directory.path().join("missing/store"));
    let mut invalid = Vec::new();
    for path in ["relative/store".into(), directory.path().join("a\0b")] {
        invalid.push(Options {
            directory: path,
            ..valid.clone()
        });
    }
    invalid.push(options(&directory.path().join("missing/../store")));
    let long = "a".repeat(1025);
    for owner in ["", " ", "a b", "a/b", "非ASCII", "a\0b", &long] {
        invalid.push(Options {
            owner: owner.into(),
            ..valid.clone()
        });
    }
    for max_payload_bytes in [0, MAX_PAYLOAD_BYTES + 1] {
        invalid.push(Options {
            max_payload_bytes,
            ..valid.clone()
        });
    }
    for options in invalid {
        for open in [Store::open, Store::open_existing] {
            assert_eq!(kind(open(options.clone())), ErrorKind::InvalidInput);
        }
    }
    assert!(entries(directory.path()).is_empty());
}

#[test]
fn the_longest_owner_and_largest_limit_are_valid() {
    let directory = tempfile::tempdir().unwrap();
    for (owner, max_payload_bytes) in [
        ("AZaz09._-".to_owned(), 1),
        ("a".repeat(1024), MAX_PAYLOAD_BYTES),
    ] {
        let options = Options {
            directory: directory.path().join(max_payload_bytes.to_string()),
            owner,
            max_payload_bytes,
        };
        Store::open(options.clone()).unwrap();
        Store::open_existing(options).unwrap();
    }
}

#[test]
fn opening_never_claims_a_directory_with_other_contents() {
    let directory = tempfile::tempdir().unwrap();
    let root = directory.path().join("nested/store");
    assert_eq!(
        kind(Store::open_existing(options(&root))),
        ErrorKind::StoreNotFound
    );
    assert!(entries(directory.path()).is_empty());

    fs::create_dir_all(&root).unwrap();
    assert_eq!(
        kind(Store::open_existing(options(&root))),
        ErrorKind::OwnerMismatch
    );
    fs::write(root.join("unrelated"), b"keep").unwrap();
    for open in [Store::open, Store::open_existing] {
        assert_eq!(kind(open(options(&root))), ErrorKind::OwnerMismatch);
    }
    for owner in ["com.example.other", "v2:com.example.other"] {
        fs::write(root.join("store-owner"), owner).unwrap();
        for open in [Store::open, Store::open_existing] {
            assert_eq!(kind(open(options(&root))), ErrorKind::OwnerMismatch);
        }
    }
    assert_eq!(
        contents(&root),
        [
            (root.join("store-owner"), b"v2:com.example.other".to_vec()),
            (root.join("unrelated"), b"keep".to_vec()),
        ]
    );
    assert_eq!(
        kind(Store::open_existing(options(&root.join("unrelated")))),
        ErrorKind::Damaged
    );
}

#[test]
fn a_foreign_owner_cannot_open_a_store() {
    let (store, _) = Fixture::saved(b"\0\xff\x80");
    let before = contents(store.directory());
    let foreign = Options::new(store.directory(), "com.example.other");
    for open in [Store::open, Store::open_existing] {
        assert_eq!(kind(open(foreign.clone())), ErrorKind::OwnerMismatch);
    }
    assert_eq!(contents(store.directory()), before);
}

#[test]
fn damaged_ownership_is_not_repaired() {
    let directory = tempfile::tempdir().unwrap();
    let root = directory.path();
    let marker = root.join("store-owner");
    fs::create_dir(&marker).unwrap();
    assert_eq!(
        kind(Store::open_existing(options(root))),
        ErrorKind::Damaged
    );
    fs::remove_dir(&marker).unwrap();
    for bytes in [
        &b""[..],
        b"com.example\nfixture",
        b"\xff",
        &[b'a'; 1025],
        b"v2:",
    ] {
        fs::write(&marker, bytes).unwrap();
        assert_eq!(
            kind(Store::open_existing(options(root))),
            ErrorKind::Damaged
        );
        assert_eq!(contents(root), [(marker.clone(), bytes.to_vec())]);
    }
}

#[test]
fn a_missing_lock_file_is_not_recreated() {
    let (store, generation) = Fixture::saved(b"payload");
    fs::remove_file(store.path("store.lock")).unwrap();
    assert_eq!(
        kind(Store::open_existing(options(store.directory()))),
        ErrorKind::Damaged
    );
    let error = store.load().unwrap_err();
    assert_eq!(error.kind(), ErrorKind::Damaged);
    assert_eq!(error.recovery_directory(), None);
    assert_eq!(
        kind(store.save(Some(&generation), b"other")),
        ErrorKind::Damaged
    );
    assert_eq!(kind(store.snapshots(None, None, 1)), ErrorKind::Damaged);
    assert!(!store.path("store.lock").exists());
}

#[test]
fn every_operation_respects_the_lock() {
    let (store, generation) = Fixture::backed_up(b"backup", b"current");
    let id = store.snapshots(None, None, 1).unwrap().snapshots[0]
        .id
        .clone();
    let review = store.review_payload(b"new").unwrap();
    let lock = hold_lock(store.directory());
    let busy = [
        store.load().map(drop),
        store.load_if_changed(&generation).map(drop),
        store.save(Some(&generation), b"new").map(drop),
        store.replace_backup(&generation),
        store.rebuild_backup(&generation),
        store.review_backup().map(drop),
        store.review_snapshot(&id, None).map(drop),
        store.review_payload(b"new").map(drop),
        store.restore(&review).map(drop),
        store.snapshots(None, None, 1).map(drop),
        store.read_snapshot(&id).map(drop),
        Store::open_existing(options(store.directory())).map(drop),
    ];
    for result in busy {
        assert_eq!(kind(result), ErrorKind::Busy);
    }
    drop(lock);
    assert_eq!(store.payload(), b"current");
}

#[test]
fn a_lost_selection_never_counts_as_an_empty_store() {
    let invalid = [
        None,
        Some(&b"\0\xff"[..]),
        Some(b"not-an-id"),
        Some(b"../../elsewhere"),
        Some(&[b'x'; 4097]),
        Some(b"00000000-0000-0000-0000-000000000000"),
    ];
    for selector in invalid {
        let (store, generation) = Fixture::saved(b"payload");
        let primary = store.primary();
        let bytes = fs::read(&primary).unwrap();
        match selector {
            Some(bytes) => fs::write(store.path(PRIMARY_SELECTOR), bytes).unwrap(),
            None => fs::remove_file(store.path(PRIMARY_SELECTOR)).unwrap(),
        }
        let store_again = store.reopen();
        assert_eq!(kind(store_again.load()), ErrorKind::Damaged);
        assert_eq!(kind(store_again.save(None, b"seed")), ErrorKind::Damaged);
        assert_eq!(
            kind(store_again.save(Some(&generation), b"edit")),
            ErrorKind::Damaged
        );
        assert_eq!(
            fs::read(store.path(PRIMARY_SELECTOR)).ok().as_deref(),
            selector
        );
        assert_eq!(fs::read(primary).unwrap(), bytes);
    }
}

#[test]
fn any_remaining_data_blocks_a_first_save() {
    for (path, blocks) in [
        (BACKUP_SELECTOR, true),
        ("active-generation", true),
        ("active-backup", true),
        ("Backups/snapshot.sqlite", true),
        ("Recovery/raw-1/file", true),
        ("BackupsV2/file", true),
        ("GenerationsV2/file", true),
        ("GenerationsV2/.generation-AbC123", true),
        ("GenerationsV2/.generation-other/.tmpGhI789", true),
        ("GenerationsV2/.generation-AbC123/.tmpGhI789-journal", true),
        ("GenerationsV2/.generation-AbC123/.tmpGhI789/child", true),
        ("GenerationsV2/.generation-AbC123/other", true),
        // An interrupted first save leaves exactly this.
        ("GenerationsV2/.generation-AbC123/.tmpGhI789", false),
    ] {
        let store = Fixture::new();
        let file = store.path(path);
        fs::create_dir_all(file.parent().unwrap()).unwrap();
        fs::write(&file, b"evidence").unwrap();
        if blocks {
            assert_eq!(kind(store.load()), ErrorKind::Damaged, "{path}");
            assert_eq!(kind(store.save(None, b"seed")), ErrorKind::Damaged);
            assert!(!store.path(PRIMARY_SELECTOR).exists());
        } else {
            assert_eq!(store.load().unwrap(), None);
            store.save(None, b"seed").unwrap();
            assert_eq!(store.payload(), b"seed");
        }
        assert_eq!(fs::read(file).unwrap(), b"evidence");
    }
}

#[test]
fn empty_managed_directories_do_not_block_a_first_save() {
    let store = Fixture::new();
    for name in [GENERATIONS, BACKUPS, "Recovery"] {
        fs::create_dir(store.path(name)).unwrap();
    }
    assert_eq!(store.load().unwrap(), None);
    store.save(None, b"payload").unwrap();
}

#[cfg(unix)]
mod links {
    use super::*;
    use std::os::unix::fs::{PermissionsExt, symlink};

    #[test]
    fn a_parent_link_is_resolved_once() {
        let directory = tempfile::tempdir().unwrap();
        let root = directory.path().canonicalize().unwrap();
        for name in ["first", "second"] {
            fs::create_dir(root.join(name)).unwrap();
        }
        let alias = root.join("alias");
        symlink(root.join("first"), &alias).unwrap();
        let store = Store::open(options(&alias.join("new/store"))).unwrap();
        assert_eq!(store.directory(), root.join("first/new/store"));
        for created in ["first/new", "first/new/store"] {
            let mode = fs::metadata(root.join(created))
                .unwrap()
                .permissions()
                .mode();
            assert_eq!(mode & 0o777, 0o700);
        }
        store.save(None, b"first").unwrap();
        fs::remove_file(&alias).unwrap();
        symlink(root.join("second"), &alias).unwrap();
        assert_eq!(store.load().unwrap().unwrap().payload, b"first");
        let other = Store::open(options(&alias.join("new/store"))).unwrap();
        assert_eq!(other.load().unwrap(), None);
    }

    #[test]
    fn a_link_at_the_root_is_refused() {
        let directory = tempfile::tempdir().unwrap();
        let target = directory.path().join("target");
        fs::create_dir(&target).unwrap();
        let alias = directory.path().join("alias");
        symlink(&target, &alias).unwrap();
        let dangling = directory.path().join("dangling");
        symlink(directory.path().join("absent"), &dangling).unwrap();
        for path in [&alias, &alias.join(""), &alias.join("."), &dangling] {
            for open in [Store::open, Store::open_existing] {
                assert_eq!(kind(open(options(path))), ErrorKind::Damaged);
            }
        }
        assert!(entries(target).is_empty());
        assert!(!directory.path().join("absent").exists());
    }

    #[test]
    fn links_inside_the_store_are_refused() {
        for name in ["store-owner", "store.lock", PRIMARY_SELECTOR, GENERATIONS] {
            let (store, generation) = Fixture::saved(b"payload");
            let outside = tempfile::tempdir().unwrap();
            let target = outside.path().join("target");
            fs::rename(store.path(name), &target).unwrap();
            symlink(&target, store.path(name)).unwrap();
            assert_eq!(kind(store.load()), ErrorKind::Damaged, "{name}");
            assert_eq!(
                kind(store.save(Some(&generation), b"new")),
                ErrorKind::Damaged
            );
        }
        for link_directory in [true, false] {
            let store = Fixture::new();
            let outside = tempfile::tempdir().unwrap();
            let file = outside.path().join(".tmpGhI789");
            fs::write(&file, b"outside").unwrap();
            let stage = store.path("GenerationsV2/.generation-AbC123");
            fs::create_dir(stage.parent().unwrap()).unwrap();
            if link_directory {
                symlink(outside.path(), &stage).unwrap();
            } else {
                fs::create_dir(&stage).unwrap();
                symlink(&file, stage.join(".tmpGhI789")).unwrap();
            }
            assert_eq!(kind(store.save(None, b"seed")), ErrorKind::Damaged);
            assert_eq!(fs::read(file).unwrap(), b"outside");
        }
    }
}

#[cfg(windows)]
mod junctions {
    use super::*;

    fn junction(directory: &Path, name: &str, target: &str) {
        let result = std::process::Command::new("cmd.exe")
            .current_dir(directory)
            .args(["/d", "/c", "mklink", "/J", name, target])
            .output()
            .unwrap();
        assert!(result.status.success(), "{result:?}");
    }

    #[test]
    fn a_parent_junction_is_resolved_and_a_root_junction_is_refused() {
        let directory = tempfile::tempdir().unwrap();
        let root = directory.path();
        fs::create_dir(root.join("real")).unwrap();
        let store = Store::open(options(&root.join("real\\store"))).unwrap();
        store.save(None, b"payload").unwrap();
        junction(root, "parent", "real");
        let through = Store::open_existing(options(&root.join("parent\\store"))).unwrap();
        assert_eq!(through.directory(), store.directory());

        junction(root, "alias", "real\\store");
        fs::create_dir(root.join("removed")).unwrap();
        junction(root, "dangling", "removed");
        fs::remove_dir(root.join("removed")).unwrap();
        for name in ["alias", "alias\\.", "dangling"] {
            for open in [Store::open, Store::open_existing] {
                assert_eq!(kind(open(options(&root.join(name)))), ErrorKind::Damaged);
            }
        }
        assert_eq!(store.load().unwrap().unwrap().payload, b"payload");
    }

    #[test]
    fn a_junction_inside_the_store_is_refused() {
        let directory = tempfile::tempdir().unwrap();
        let root = directory.path().join("store");
        let store = Store::open(options(&root)).unwrap();
        let generation = store.save(None, b"payload").unwrap();
        fs::rename(root.join(GENERATIONS), directory.path().join("moved")).unwrap();
        junction(&root, GENERATIONS, "..\\moved");
        let before = contents(&directory.path().join("moved"));
        assert_eq!(kind(store.load()), ErrorKind::Damaged);
        assert_eq!(
            kind(store.save(Some(&generation), b"new")),
            ErrorKind::Damaged
        );
        assert_eq!(contents(&directory.path().join("moved")), before);
    }
}
