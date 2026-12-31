use crate::*;
use configuration_storage::{MAX_PAGE_SIZE, SnapshotRef, SnapshotSource};
use std::time::{Duration, UNIX_EPOCH};
use uuid::Uuid;

fn all(store: &Store) -> Vec<SnapshotRef> {
    store.snapshots(None, None, 64).unwrap().snapshots
}

#[test]
fn an_empty_store_lists_nothing() {
    let store = Fixture::new();
    let page = store.snapshots(None, None, 64).unwrap();
    assert!(page.snapshots.is_empty() && page.next.is_none());
    let id = Uuid::new_v4().to_string();
    assert_eq!(
        kind(store.read_snapshot(&format!("native:{id}"))),
        ErrorKind::SnapshotNotFound
    );
    assert_eq!(store.load().unwrap(), None);
    assert!(!store.path(GENERATIONS).exists());
}

#[test]
fn replaced_snapshots_can_be_found_and_restored() {
    let (store, _) = Fixture::backed_up(b"backup", b"latest");
    let latest = store.load().unwrap().unwrap();
    store.restore(&store.review_backup().unwrap()).unwrap();

    let listed = all(&store);
    let selected = |source| {
        let mut selected: Vec<_> = listed
            .iter()
            .filter(|entry| entry.source == source)
            .map(|entry| entry.selected)
            .collect();
        selected.sort();
        selected
    };
    assert_eq!(
        selected(SnapshotSource::Generation),
        [Some(false), Some(true)]
    );
    assert_eq!(selected(SnapshotSource::Backup), [Some(true)]);

    let replaced = listed
        .iter()
        .find(|entry| entry.selected == Some(false))
        .unwrap();
    let before = contents(store.directory());
    let read = store.read_snapshot(&replaced.id).unwrap();
    assert_eq!(read.snapshot, latest);
    assert_eq!(
        (read.source, read.selected),
        (replaced.source, replaced.selected)
    );
    let review = store
        .review_snapshot(&replaced.id, Some(&latest.generation))
        .unwrap();
    assert_eq!(review.payload(), b"latest");
    assert_eq!(review.generation(), Some(&latest.generation));
    assert_eq!(review.modified_at(), Some(read.modified_at));
    assert_eq!(contents(store.directory()), before);
    let restored = store.restore(&review).unwrap();
    assert_ne!(restored, latest.generation);
    assert_eq!(store.payload(), b"latest");
}

#[test]
fn file_dates_are_exact() {
    let (store, generation) = Fixture::saved(b"payload");
    store.replace_backup(&generation).unwrap();
    let id = all(&store)
        .into_iter()
        .find(|entry| entry.source == SnapshotSource::Generation)
        .unwrap()
        .id;
    for date in [
        UNIX_EPOCH - Duration::from_millis(1250),
        UNIX_EPOCH,
        UNIX_EPOCH + Duration::from_nanos(200),
    ] {
        for path in [store.primary(), store.backup()] {
            let file = fs::OpenOptions::new().write(true).open(path).unwrap();
            file.set_modified(date).unwrap();
        }
        assert_eq!(store.read_snapshot(&id).unwrap().modified_at, date);
        assert_eq!(store.review_backup().unwrap().modified_at(), Some(date));
        let page = store.summarize_snapshots(None, None, 64, |_| Some(()));
        assert!(
            page.unwrap()
                .entries
                .iter()
                .all(|entry| entry.modified_at == date)
        );
    }
}

#[test]
fn a_changed_snapshot_is_not_reviewed_under_its_old_generation() {
    let (store, first) = Fixture::saved(b"first");
    let id = all(&store)[0].id.clone();
    let held = store.read_snapshot(&id).unwrap();
    let writer = store.reopen();
    let second = writer.save(Some(&first), b"second").unwrap();
    assert_eq!(
        kind(store.review_snapshot(&id, Some(&first))),
        ErrorKind::Changed
    );
    assert_eq!(
        store.read_snapshot(&id).unwrap().snapshot.payload,
        b"second"
    );
    assert_eq!(held.snapshot.payload, b"first");
    // Looking does not entitle an old edit to overwrite what was seen.
    assert_eq!(
        kind(store.save(Some(&first), b"stale")),
        ErrorKind::Conflict
    );
    store.review_snapshot(&id, Some(&second)).unwrap();
}

#[test]
fn pages_are_ordered_and_skip_unmanaged_files() {
    let store = Fixture::new();
    let mut expected = Vec::new();
    for (directory, prefix) in [(GENERATIONS, "native:"), (BACKUPS, "native:backup:")] {
        fs::create_dir(store.path(directory)).unwrap();
        for _ in 0..130 {
            let id = Uuid::new_v4().to_string();
            fs::write(store.path(directory).join(format!("{id}.snapshot")), []).unwrap();
            expected.push(format!("{prefix}{id}"));
        }
        fs::write(store.path(directory).join("notes.snapshot"), []).unwrap();
        fs::create_dir(
            store
                .path(directory)
                .join(format!("{}.snapshot", Uuid::new_v4())),
        )
        .unwrap();
    }
    expected.sort();

    for limit in [1, 17, 130, MAX_PAGE_SIZE] {
        let mut seen = Vec::new();
        let mut after = None;
        loop {
            let page = store.snapshots(None, after.as_deref(), limit).unwrap();
            assert!(page.snapshots.len() <= limit);
            assert!(page.snapshots.iter().all(|entry| entry.selected.is_none()));
            seen.extend(page.snapshots.into_iter().map(|entry| entry.id));
            after = page.next;
            if after.is_none() {
                break;
            }
        }
        assert_eq!(seen, expected);
    }
    let end = store
        .snapshots(None, expected.last().map(String::as_str), 1)
        .unwrap();
    assert!(end.snapshots.is_empty() && end.next.is_none());
}

#[test]
fn malformed_ids_and_limits_are_rejected() {
    let (store, _) = Fixture::saved(b"payload");
    for id in [
        "",
        "..",
        "../other.sqlite",
        "/tmp/other",
        "00000000-0000-0000-0000-000000000000.sqlite",
        "A0000000-0000-0000-0000-000000000000",
        "native:backup:snapshot",
        "native:../../other",
        "backup:native:00000000-0000-0000-0000-000000000000",
    ] {
        assert_eq!(kind(store.read_snapshot(id)), ErrorKind::InvalidInput);
        assert_eq!(
            kind(store.review_snapshot(id, None)),
            ErrorKind::InvalidInput
        );
        assert_eq!(
            kind(store.snapshots(None, Some(id), 64)),
            ErrorKind::InvalidInput
        );
    }
    for limit in [0, MAX_PAGE_SIZE + 1] {
        assert_eq!(
            kind(store.snapshots(None, None, limit)),
            ErrorKind::InvalidInput
        );
    }
    let id = all(&store)[0].id.clone();
    assert_eq!(
        kind(store.snapshots(Some(SnapshotSource::Backup), Some(&id), 1)),
        ErrorKind::InvalidInput
    );
}

#[test]
fn one_source_works_while_the_other_is_unreadable() {
    let (store, _) = Fixture::backed_up(b"backup", b"current");
    for (directory, healthy, broken) in [
        (BACKUPS, SnapshotSource::Generation, SnapshotSource::Backup),
        (
            GENERATIONS,
            SnapshotSource::Backup,
            SnapshotSource::Generation,
        ),
    ] {
        let path = store.path(directory);
        fs::rename(&path, store.path("moved")).unwrap();
        fs::write(&path, b"obstacle").unwrap();
        let page = store.snapshots(Some(healthy), None, 64).unwrap();
        assert_eq!(page.snapshots.len(), 1);
        for source in [None, Some(broken)] {
            assert_eq!(kind(store.snapshots(source, None, 64)), ErrorKind::Damaged);
        }
        fs::remove_file(&path).unwrap();
        fs::rename(store.path("moved"), path).unwrap();
    }
}

#[test]
fn an_unknown_selection_does_not_hide_snapshots() {
    for (selector, bytes, expected) in [
        (PRIMARY_SELECTOR, None, None),
        (PRIMARY_SELECTOR, Some(&b"\xff\0"[..]), None),
        (PRIMARY_SELECTOR, Some(&[b'x'; 4097][..]), None),
        (BACKUP_SELECTOR, None, None),
        (BACKUP_SELECTOR, Some(b"\xff"), None),
        (
            BACKUP_SELECTOR,
            Some(b"00000000-0000-0000-0000-000000000000"),
            Some(false),
        ),
    ] {
        let (store, _) = Fixture::backed_up(b"backup", b"current");
        match bytes {
            Some(bytes) => fs::write(store.path(selector), bytes).unwrap(),
            None => fs::remove_file(store.path(selector)).unwrap(),
        }
        for entry in all(&store) {
            let affected =
                (entry.source == SnapshotSource::Backup) == (selector == BACKUP_SELECTOR);
            let expected = if affected { expected } else { Some(true) };
            assert_eq!(entry.selected, expected);
            assert_eq!(store.read_snapshot(&entry.id).unwrap().selected, expected);
        }
        assert!(!store.path("Recovery").exists());
    }
}

#[test]
fn summaries_skip_what_cannot_be_read_or_used() {
    let (store, generation) = Fixture::saved(b"payload");
    let damaged = "native:00000000-0000-0000-0000-000000000000";
    let path = store.path("GenerationsV2/00000000-0000-0000-0000-000000000000.snapshot");
    fs::write(&path, b"damage").unwrap();

    let first = store
        .summarize_snapshots(None, None, 1, |_| -> Option<()> {
            panic!("unverified bytes reached the caller")
        })
        .unwrap();
    assert!(first.entries.is_empty() && first.skipped);
    assert_eq!(first.next.as_deref(), Some(damaged));

    let last = store
        .summarize_snapshots(None, first.next.as_deref(), 1, |payload| {
            // The store is free for other calls here.
            assert_eq!(store.payload(), payload);
            Some(payload.len())
        })
        .unwrap();
    assert!(!last.skipped && last.next.is_none());
    assert_eq!(last.entries.len(), 1);
    assert_eq!(last.entries[0].generation, generation);
    assert_eq!(last.entries[0].summary, 7);

    let rejected = store
        .summarize_snapshots(None, first.next.as_deref(), 1, |_| None::<()>)
        .unwrap();
    assert!(rejected.entries.is_empty() && rejected.skipped);
}

#[test]
fn a_kept_backup_outlives_damage_to_everything_selected() {
    let (store, generation) = Fixture::backed_up(b"kept", b"current");
    let kept = store.selected(BACKUP_SELECTOR);
    store.rebuild_backup(&generation).unwrap();
    // The same UUID in both directories must not be confused.
    fs::copy(
        store.primary(),
        store.path(GENERATIONS).join(format!("{kept}.snapshot")),
    )
    .unwrap();
    fs::write(store.primary(), b"damage").unwrap();
    fs::write(store.backup(), b"damage").unwrap();
    assert_eq!(kind(store.review_backup()), ErrorKind::Damaged);
    assert_eq!(all(&store).len(), 4);

    let review = store
        .review_snapshot(&format!("native:backup:{kept}"), None)
        .unwrap();
    store.restore(&review).unwrap();
    assert_eq!(store.payload(), b"kept");
}

#[cfg(unix)]
#[test]
fn links_are_not_listed_or_followed() {
    let (store, _) = Fixture::saved(b"payload");
    let id = Uuid::new_v4();
    std::os::unix::fs::symlink(
        store.primary(),
        store.path(GENERATIONS).join(format!("{id}.snapshot")),
    )
    .unwrap();
    assert_eq!(all(&store).len(), 1);
    assert_eq!(
        kind(store.read_snapshot(&format!("native:{id}"))),
        ErrorKind::Damaged
    );
}

#[cfg(target_os = "macos")]
#[test]
fn a_read_only_lock_file_still_allows_inspection() {
    use std::os::unix::fs::PermissionsExt;

    let (store, _) = Fixture::backed_up(b"backup", b"current");
    let writer = fs::OpenOptions::new()
        .read(true)
        .write(true)
        .open(store.path("store.lock"))
        .unwrap();
    fs::set_permissions(store.path("store.lock"), fs::Permissions::from_mode(0o400)).unwrap();
    let before = contents(store.directory());
    let reader = store.reopen();
    for entry in all(&reader) {
        reader.read_snapshot(&entry.id).unwrap();
    }
    writer.lock().unwrap();
    assert_eq!(kind(reader.snapshots(None, None, 1)), ErrorKind::Busy);
    drop(writer);
    assert_eq!(contents(store.directory()), before);
}
