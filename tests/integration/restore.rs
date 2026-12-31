use crate::*;
use configuration_storage::Review;

#[test]
fn a_restore_keeps_the_replaced_file_and_invalidates_old_edits() {
    let (store, generation) = Fixture::saved(b"original");
    let primary = store.primary();
    let bytes = fs::read(&primary).unwrap();
    let before = contents(store.directory());
    let review = store.review_payload(b"imported").unwrap();
    assert_eq!(review.payload(), b"imported");
    assert_eq!((review.generation(), review.modified_at()), (None, None));
    assert_eq!(contents(store.directory()), before);

    let restored = store.restore(&review).unwrap();
    assert_eq!(store.payload(), b"imported");
    assert_ne!(restored, generation);
    assert_ne!(store.primary(), primary);
    assert_eq!(fs::read(primary).unwrap(), bytes);
    assert_eq!(
        kind(store.save(Some(&generation), b"stale")),
        ErrorKind::Conflict
    );
    assert_eq!(kind(store.restore(&review)), ErrorKind::Changed);
    store.save(Some(&restored), b"edit").unwrap();
}

#[test]
fn an_empty_store_can_be_restored() {
    let store = Fixture::new();
    let review = store.review_payload(b"").unwrap();
    assert_eq!(store.load().unwrap(), None);
    store.restore(&review).unwrap();
    assert_eq!(store.payload(), b"");
    assert_eq!(entries(store.path(GENERATIONS)).len(), 1);
}

#[test]
fn payload_limits_apply_before_the_lock() {
    let store = Fixture::new();
    let _lock = hold_lock(store.directory());
    assert_eq!(
        kind(store.review_payload(vec![0; 4097])),
        ErrorKind::InvalidInput
    );
    assert_eq!(kind(store.review_payload(vec![0; 4096])), ErrorKind::Busy);
}

fn reviews(store: &Store) -> [Review; 3] {
    let id = store.snapshots(None, None, 1).unwrap().snapshots[0]
        .id
        .clone();
    [
        store.review_payload(b"portable").unwrap(),
        store.review_backup().unwrap(),
        store.review_snapshot(&id, None).unwrap(),
    ]
}

#[test]
fn a_review_expires_when_the_current_files_change() {
    type Change = fn(&Fixture);
    let changes: [Change; 8] = [
        |store| {
            let generation = store.load().unwrap().unwrap().generation;
            store.save(Some(&generation), b"newer").unwrap();
        },
        |store| fs::write(store.primary(), b"damage").unwrap(),
        |store| fs::remove_file(store.primary()).unwrap(),
        |store| fs::rename(store.path(GENERATIONS), store.path("moved")).unwrap(),
        |store| fs::write(sidecar(&store.primary(), "-journal"), b"").unwrap(),
        |store| fs::write(sidecar(&store.primary(), "-wal"), b"").unwrap(),
        |store| fs::write(store.path(PRIMARY_SELECTOR), b"damage").unwrap(),
        |store| fs::remove_file(store.path(PRIMARY_SELECTOR)).unwrap(),
    ];
    for (index, change) in changes.into_iter().enumerate() {
        let (store, _) = Fixture::backed_up(b"backup", b"current");
        let reviews = reviews(&store);
        change(&store);
        let before = contents(store.directory());
        for review in &reviews {
            assert_eq!(
                kind(store.restore(review)),
                ErrorKind::Changed,
                "{index} {review:?}"
            );
        }
        assert_eq!(contents(store.directory()), before);
        let review = store.review_backup().unwrap();
        store.restore(&review).unwrap();
        assert_eq!(store.payload(), b"backup");
    }
}

#[test]
fn a_backup_review_expires_when_the_backup_changes() {
    let (store, generation) = Fixture::saved(b"payload");
    store.replace_backup(&generation).unwrap();
    let review = store.review_backup().unwrap();
    store.rebuild_backup(&generation).unwrap();
    assert_eq!(kind(store.restore(&review)), ErrorKind::Changed);
    let review = store.review_backup().unwrap();
    fs::write(sidecar(&store.backup(), "-wal"), b"rival").unwrap();
    assert_eq!(kind(store.restore(&review)), ErrorKind::Changed);
    assert_eq!(store.load().unwrap().unwrap().generation, generation);
}

#[test]
fn a_review_belongs_to_one_store() {
    let (first, _) = Fixture::saved(b"first");
    let (second, _) = Fixture::saved(b"second");
    let review = first.review_payload(b"new").unwrap();
    assert_eq!(kind(second.restore(&review)), ErrorKind::Changed);
    first.reopen().restore(&review).unwrap();
    assert_eq!(first.payload(), b"new");
}

#[test]
fn a_damaged_selector_is_copied_before_it_is_replaced() {
    for selector in [
        &b"damaged"[..],
        b"v2:11111111-1111-4111-8111-111111111111",
        b"\xff\0",
        &[b'x'; 4097],
    ] {
        for from_backup in [false, true] {
            let (store, generation) = Fixture::backed_up(b"backup", b"current");
            let primary = store.primary();
            let bytes = fs::read(&primary).unwrap();
            fs::write(store.path(PRIMARY_SELECTOR), selector).unwrap();
            assert_eq!(
                kind(store.save(Some(&generation), b"edit")),
                ErrorKind::Damaged
            );
            let review = if from_backup {
                store.review_backup().unwrap()
            } else {
                store.review_payload(b"portable").unwrap()
            };
            store.restore(&review).unwrap();
            assert_eq!(store.payload(), review.payload());
            assert_eq!(fs::read(primary).unwrap(), bytes);
            let copies: Vec<_> = contents(&store.path("Recovery"))
                .into_iter()
                .filter(|(path, _)| path.ends_with(PRIMARY_SELECTOR))
                .collect();
            assert_eq!(copies.len(), 1);
            assert_eq!(copies[0].1, selector);
        }
    }
}

#[test]
fn a_restore_stops_if_the_selector_cannot_be_copied() {
    let (store, _) = Fixture::saved(b"original");
    let review = store.review_payload(b"imported").unwrap();
    fs::write(store.path("Recovery"), b"obstacle").unwrap();
    let before = contents(store.directory());
    assert_eq!(kind(store.restore(&review)), ErrorKind::Damaged);
    assert_eq!(contents(store.directory()), before);
    fs::remove_file(store.path("Recovery")).unwrap();
    store.restore(&review).unwrap();
    assert_eq!(store.payload(), b"imported");
}

#[test]
fn a_backup_restores_a_store_that_lost_everything_else() {
    let (store, generation) = Fixture::backed_up(b"backup", b"current");
    let backup = fs::read(store.backup()).unwrap();
    fs::remove_file(store.path(PRIMARY_SELECTOR)).unwrap();
    fs::remove_dir_all(store.path(GENERATIONS)).unwrap();
    assert_eq!(kind(store.load()), ErrorKind::Damaged);
    assert_eq!(kind(store.save(None, b"seed")), ErrorKind::Damaged);

    let restored = store.restore(&store.review_backup().unwrap()).unwrap();
    assert_ne!(restored, generation);
    assert_eq!(store.payload(), b"backup");
    assert_eq!(fs::read(store.backup()).unwrap(), backup);
}
