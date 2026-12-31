//! Tests that interfere with the files at a chosen point of an operation.

use crate::{
    BackupAction, Error, ErrorKind, Generation, Options, Result, Review, Snapshot, Store,
    files::{self, Layout},
    format,
    publish::{Publication, Staged, publish_snapshot},
};
use sha2::{Digest, Sha256};
use std::{
    cell::{Cell, RefCell},
    fs,
    path::{Path, PathBuf},
    rc::Rc,
};
use uuid::Uuid;

const NATIVE: Layout = Layout::Native;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Phase {
    BeforeOwnedLock,
    BeforeSaveRevalidation,
    CapturePathResolved,
    ReadBackupCaptured,
    RotationAdmitted,
    RotationCaptured,
    BeforeRotationPublication,
    BackupPublished,
    ReconstructionAdmitted,
    SelectorCaptured,
    RestoreAdmitted,
    FreshBackupStaged,
    FreshGenerationStaged,
    BeforeInitialSelectorPublication,
    BeforeNativeOwnerPublication,
}

type Hook = Box<dyn FnMut(Phase)>;
thread_local! {
    static HOOK: RefCell<Option<Hook>> = const { RefCell::new(None) };
}

pub(crate) fn phase(phase: Phase) {
    HOOK.with(|hook| {
        if let Some(hook) = hook.borrow_mut().as_mut() {
            hook(phase);
        }
    });
}

/// Run `action` while `hook` sees every phase it reaches.
fn interfere<T>(hook: impl FnMut(Phase) + 'static, action: impl FnOnce() -> T) -> T {
    struct Clear;
    impl Drop for Clear {
        fn drop(&mut self) {
            HOOK.with(|hook| *hook.borrow_mut() = None);
        }
    }
    HOOK.with(|slot| *slot.borrow_mut() = Some(Box::new(hook)));
    let _clear = Clear;
    action()
}

/// Run `action` and call `change` when it reaches `at`.
fn at<T>(at: Phase, mut change: impl FnMut() + 'static, action: impl FnOnce() -> T) -> T {
    interfere(
        move |phase| {
            if phase == at {
                change();
            }
        },
        action,
    )
}

struct Fixture {
    _directory: tempfile::TempDir,
    store: Store,
}

impl std::ops::Deref for Fixture {
    type Target = Store;

    fn deref(&self) -> &Store {
        &self.store
    }
}

fn fixture() -> Fixture {
    let directory = tempfile::tempdir().unwrap();
    let store = Store::open(Options {
        max_payload_bytes: 128 * 1024,
        ..Options::new(directory.path(), "com.example.fixture")
    })
    .unwrap();
    Fixture {
        _directory: directory,
        store,
    }
}

impl Fixture {
    fn saved(payload: &[u8]) -> (Self, Generation) {
        let fixture = fixture();
        let generation = fixture.save(None, payload).unwrap();
        (fixture, generation)
    }

    /// A store whose backup holds `backup` and whose current payload is `current`.
    fn backed_up(backup: &[u8], current: &[u8]) -> (Self, Generation) {
        let (fixture, generation) = Self::saved(backup);
        fixture.replace_backup_with(&generation).unwrap();
        let generation = fixture.save(Some(&generation), current).unwrap();
        (fixture, generation)
    }

    fn replace_backup_with(&self, generation: &Generation) -> Result<()> {
        self.back_up(generation, |_| Ok(BackupAction::Replace))
    }

    fn primary(&self) -> PathBuf {
        self.selected(self.layout().unwrap()).unwrap().unwrap()
    }

    fn backup(&self) -> PathBuf {
        self.backup_path(self.root(), NATIVE).unwrap()
    }

    fn primary_selector(&self) -> PathBuf {
        self.root().join(NATIVE.active_generation())
    }

    fn backup_selector(&self) -> PathBuf {
        self.root().join(NATIVE.active_backup())
    }

    fn payload(&self) -> Vec<u8> {
        self.load().unwrap().unwrap().payload
    }

    fn backup_payload(&self) -> Vec<u8> {
        self.review_backup().unwrap().payload().to_vec()
    }

    /// Write an unselected, valid snapshot next to the others.
    fn plant(&self, directory: &str, payload: &[u8]) -> (String, PathBuf) {
        let id = Uuid::new_v4().to_string();
        let path = self
            .root()
            .join(directory)
            .join(NATIVE.snapshot_filename(&id));
        let (staged, _) = format::stage_new(self.root(), &self.options, payload, None).unwrap();
        fs::copy(&staged, &path).unwrap();
        (id, path)
    }
}

fn kind<T>(result: Result<T>) -> ErrorKind {
    result.err().expect("the operation should fail").kind()
}

fn entries(directory: &Path) -> Vec<PathBuf> {
    fs::read_dir(directory)
        .unwrap()
        .map(|entry| entry.unwrap().path())
        .collect()
}

fn corrupt(path: &Path) -> Vec<u8> {
    let mut bytes = fs::read(path).unwrap();
    *bytes.last_mut().unwrap() ^= 1;
    fs::write(path, &bytes).unwrap();
    bytes
}

fn assert_preserved(error: &Error, path: &Path) {
    let preserved = error
        .recovery_directory()
        .unwrap()
        .join(path.file_name().unwrap());
    assert_eq!(fs::read(preserved).unwrap(), fs::read(path).unwrap());
}

#[test]
fn a_save_verifies_the_current_file_again_after_staging() {
    let (store, generation) = Fixture::saved(b"first");
    let primary = store.primary();
    let selector = fs::read(store.primary_selector()).unwrap();
    let hook_path = primary.clone();
    let error = at(
        Phase::BeforeSaveRevalidation,
        move || drop(corrupt(&hook_path)),
        || store.save(Some(&generation), b"second"),
    )
    .unwrap_err();
    assert_eq!(error.kind(), ErrorKind::Damaged);
    assert_preserved(&error, &primary);
    assert_eq!(fs::read(store.primary_selector()).unwrap(), selector);
}

#[test]
fn a_save_checks_ownership_again_under_the_lock() {
    let (store, generation) = Fixture::saved(b"original");
    let primary = store.primary();
    let before = fs::read(&primary).unwrap();
    let root = store.root().to_owned();
    let result = at(
        Phase::BeforeOwnedLock,
        move || {
            let _rival = files::existing_lock(&root).unwrap();
            fs::write(root.join("store-owner"), b"new.owner").unwrap();
        },
        || {
            store.save_checked(Some(&generation), b"stale", || -> Result<()> {
                panic!("the check ran for a store that changed owner")
            })
        },
    );
    assert_eq!(kind(result), ErrorKind::OwnerMismatch);
    assert_eq!(fs::read(primary).unwrap(), before);
}

#[test]
fn a_first_save_yields_to_a_rival_selection() {
    let store = fixture();
    let (rival, _) = Fixture::saved(b"rival");
    let selected = rival.primary();
    let marker = fs::read(rival.primary_selector()).unwrap();
    let root = store.root().to_owned();
    let result = at(
        Phase::BeforeInitialSelectorPublication,
        move || {
            let name = selected.file_name().unwrap();
            fs::copy(&selected, root.join(NATIVE.generations()).join(name)).unwrap();
            fs::write(root.join(NATIVE.active_generation()), &marker).unwrap();
        },
        || store.save(None, b"uncommitted"),
    );
    assert_eq!(kind(result), ErrorKind::Conflict);
    assert_eq!(store.payload(), b"rival");
    assert_eq!(entries(&store.root().join(NATIVE.generations())).len(), 1);
}

#[test]
fn a_first_save_stops_when_signs_of_other_data_appear() {
    for (place, expected) in [
        ("Recovery", ErrorKind::Damaged),
        (NATIVE.backups(), ErrorKind::Damaged),
        ("-journal", ErrorKind::Damaged),
        ("", ErrorKind::Conflict),
    ] {
        let store = fixture();
        let root = store.root().to_owned();
        let result = at(
            Phase::FreshGenerationStaged,
            move || {
                let file = if place.is_empty() || place.starts_with('-') {
                    let staged = entries(&root.join(NATIVE.generations())).remove(0);
                    files::family_member(&staged, place)
                } else {
                    fs::create_dir(root.join(place)).unwrap();
                    root.join(place).join("evidence")
                };
                fs::write(file, b"evidence").unwrap();
            },
            || store.save(None, b"uncommitted"),
        );
        assert_eq!(kind(result), expected, "{place}");
        assert!(!store.primary_selector().exists());
        assert_eq!(kind(store.load()), ErrorKind::Damaged);
        let kept = [place, NATIVE.generations()].iter().any(|directory| {
            let directory = store.root().join(directory);
            directory.is_dir()
                && entries(&directory)
                    .iter()
                    .any(|file| fs::read(file).is_ok_and(|bytes| bytes == b"evidence"))
        });
        assert!(kept, "{place}");
    }
}

#[test]
fn a_failed_first_save_can_be_repeated() {
    let store = fixture();
    let root = store.root().to_owned();
    let obstacle = root.join(NATIVE.active_generation());
    let hook_obstacle = obstacle.clone();
    let result = at(
        Phase::BeforeInitialSelectorPublication,
        move || fs::create_dir(&hook_obstacle).unwrap(),
        || store.save(None, b"payload"),
    );
    assert!(result.is_err());
    fs::remove_dir(obstacle).unwrap();
    assert_eq!(
        entries(&root.join(NATIVE.generations())),
        [] as [PathBuf; 0]
    );
    store.save(None, b"payload").unwrap();
    assert_eq!(store.payload(), b"payload");
}

#[test]
fn bytes_swapped_after_staging_are_never_selected() {
    let store = fixture();
    let directory = store.root().join(NATIVE.generations());
    files::directory(&directory).unwrap();
    let mut digest = Sha256::new();
    let (path, _) =
        format::stage_new(store.root(), &store.options, b"checked", Some(&mut digest)).unwrap();
    let (other, _) = format::stage_new(store.root(), &store.options, b"swapped", None).unwrap();
    let swapped = fs::read(&other).unwrap();
    fs::write(&path, &swapped).unwrap();
    let staged = Staged {
        path,
        digest: digest.finalize().into(),
    };
    let result: Result<()> = publish_snapshot(
        staged,
        &directory,
        &store.primary_selector(),
        ErrorKind::Conflict,
        |_| Ok(Publication::Create),
        |_, _| panic!("the swapped file was selected"),
    );
    assert_eq!(kind(result), ErrorKind::Conflict);
    assert!(!store.primary_selector().exists());
    let kept = entries(&directory);
    assert_eq!(kept.len(), 1);
    assert_eq!(fs::read(&kept[0]).unwrap(), swapped);
}

#[test]
fn a_failed_backup_leaves_a_rival_write_at_the_new_name() {
    for rebuild in [false, true] {
        for mutation in [Phase::FreshBackupStaged, Phase::BeforeRotationPublication] {
            let (store, generation) = if rebuild {
                Fixture::backed_up(b"previous", b"current")
            } else {
                Fixture::saved(b"current")
            };
            let previous = rebuild.then(|| store.backup());
            let selection = fs::read(store.backup_selector()).ok();
            let backups = store.root().join(NATIVE.backups());
            let (hook_backups, hook_previous) = (backups.clone(), previous.clone());
            let result = at(
                mutation,
                move || {
                    let fresh = entries(&hook_backups)
                        .into_iter()
                        .find(|path| Some(path) != hook_previous.as_ref())
                        .unwrap();
                    fs::write(fresh, b"rival").unwrap();
                },
                || {
                    if rebuild {
                        store.rebuild_backup(&generation)
                    } else {
                        store.replace_backup_with(&generation)
                    }
                },
            );
            assert_eq!(kind(result), ErrorKind::Changed);
            assert_eq!(fs::read(store.backup_selector()).ok(), selection);
            let mut fresh = entries(&backups);
            fresh.retain(|path| Some(path) != previous.as_ref());
            assert_eq!(fresh.len(), 1);
            assert_eq!(fs::read(&fresh[0]).unwrap(), b"rival");
            if rebuild {
                assert_eq!(store.backup_payload(), b"previous");
            }
            assert_eq!(store.payload(), b"current");
        }
    }
}

#[test]
fn a_backup_never_overwrites_a_file_that_was_not_reviewed() {
    for attack in [Phase::RotationAdmitted, Phase::RotationCaptured] {
        let (store, generation) = Fixture::backed_up(b"reviewed A", b"current");
        let path_a = store.backup();
        let raw_a = fs::read(&path_a).unwrap();
        let (id_b, path_b) = store.plant(NATIVE.backups(), b"unreviewed B");
        let raw_b = fs::read(&path_b).unwrap();
        let marker = store.backup_selector();
        let marker_a = fs::read(&marker).unwrap();
        let (hook_marker, hook_marker_a) = (marker.clone(), marker_a.clone());
        // Point the selector at B for part of the operation, then put A back.
        let result = interfere(
            move |phase| {
                if phase == attack {
                    fs::write(&hook_marker, &id_b).unwrap();
                } else if phase == Phase::BeforeRotationPublication {
                    fs::write(&hook_marker, &hook_marker_a).unwrap();
                }
            },
            || store.replace_backup_with(&generation),
        );
        fs::write(marker, marker_a).unwrap();
        assert_eq!(fs::read(&path_b).unwrap(), raw_b);
        if attack == Phase::RotationAdmitted {
            assert_eq!(kind(result), ErrorKind::Changed);
            assert_eq!(fs::read(&path_a).unwrap(), raw_a);
        } else {
            result.unwrap();
            assert_eq!(store.backup_payload(), b"current");
        }
    }
}

#[test]
fn an_invalid_selection_never_exposes_a_copied_but_unselected_backup() {
    for marker in [Some(Uuid::new_v4().to_string()), None] {
        let (store, generation) = Fixture::backed_up(b"unreviewed B", b"current");
        let path = store.backup();
        let raw = fs::read(&path).unwrap();
        let selector = store.backup_selector();
        let valid = fs::read(&selector).unwrap();
        let set = |marker: &Option<String>| match marker {
            Some(id) => fs::write(&selector, id).unwrap(),
            None => fs::remove_file(&selector).unwrap(),
        };
        set(&marker);
        assert_eq!(kind(store.review_backup()), ErrorKind::Damaged);
        fs::write(&selector, &valid).unwrap();
        let revision_of_invalid = {
            set(&marker);
            let revision = crate::backup::BackupRevision {
                primary_layout: NATIVE,
                backup_layout: NATIVE,
                primary: files::selection_fingerprint_at(store.root(), NATIVE).unwrap(),
                backup: files::backup_fingerprint_at(store.root(), None, NATIVE).unwrap(),
            };
            fs::write(&selector, &valid).unwrap();
            revision
        };
        assert_eq!(
            kind(store.copy_backup(&path, &revision_of_invalid)),
            ErrorKind::Changed
        );
        set(&marker);
        // A damaged selection keeps its files and gets a fresh backup.
        store.replace_backup_with(&generation).unwrap();
        assert_eq!(store.backup_payload(), b"current");
        assert_eq!(fs::read(path).unwrap(), raw);
    }
}

#[test]
fn a_copy_must_match_the_reviewed_backup_even_if_the_original_returns() {
    let (store, _) = Fixture::backed_up(b"backup A", b"current");
    let path = store.backup();
    let raw_a = fs::read(&path).unwrap();
    let (_, path_b) = store.plant(NATIVE.generations(), b"backup B");
    let raw_b = fs::read(path_b).unwrap();
    let hook_path = path.clone();
    let result = at(
        Phase::CapturePathResolved,
        move || fs::write(&hook_path, &raw_b).unwrap(),
        || store.review_backup(),
    );
    assert_eq!(kind(result), ErrorKind::Changed);
    fs::write(&path, raw_a).unwrap();
    assert_eq!(store.backup_payload(), b"backup A");
}

#[test]
fn a_review_never_combines_two_backup_selections() {
    let (store, generation) = Fixture::backed_up(b"first", b"second");
    let first = fs::read(store.backup_selector()).unwrap();
    store.rebuild_backup(&generation).unwrap();
    let marker = store.backup_selector();
    let second = fs::read(&marker).unwrap();
    fs::write(&marker, first).unwrap();
    assert_eq!(store.backup_payload(), b"first");
    let result = at(
        Phase::ReadBackupCaptured,
        move || fs::write(&marker, &second).unwrap(),
        || store.review_backup(),
    );
    assert_eq!(kind(result), ErrorKind::Changed);
    assert_eq!(store.backup_payload(), b"second");
}

#[test]
fn a_backup_that_appears_after_the_review_is_not_replaced() {
    let (store, generation) = Fixture::saved(b"current");
    let path = store.backup();
    let hook_path = path.clone();
    let mut admitted = false;
    let result = interfere(
        move |phase| {
            if phase == Phase::RotationAdmitted {
                admitted = true;
            } else if admitted && phase == Phase::CapturePathResolved {
                fs::create_dir_all(hook_path.parent().unwrap()).unwrap();
                fs::write(&hook_path, b"rival").unwrap();
            }
        },
        || {
            store.back_up(&generation, |_| -> Result<_> {
                panic!("nothing to review")
            })
        },
    );
    assert_eq!(kind(result), ErrorKind::Damaged);
    assert_eq!(fs::read(path).unwrap(), b"rival");
    assert!(!store.backup_selector().exists());
}

#[test]
fn a_backup_succeeds_only_if_it_reads_back() {
    let (store, generation) = Fixture::backed_up(b"previous", b"current");
    let (rival, _) = store.plant(NATIVE.backups(), b"rival");
    let marker = store.backup_selector();
    let result = at(
        Phase::BackupPublished,
        move || fs::write(&marker, &rival).unwrap(),
        || store.replace_backup_with(&generation),
    );
    assert_eq!(kind(result), ErrorKind::Conflict);

    let (store, generation) = Fixture::saved(b"current");
    let root = store.root().to_owned();
    let error = at(
        Phase::BackupPublished,
        move || {
            let id = fs::read_to_string(root.join(NATIVE.active_backup())).unwrap();
            let name = NATIVE.snapshot_filename(&id);
            corrupt(&root.join(NATIVE.backups()).join(name));
        },
        || store.replace_backup_with(&generation),
    )
    .unwrap_err();
    assert_eq!(error.kind(), ErrorKind::Damaged);
    assert_preserved(&error, &store.backup());
}

#[test]
fn an_unchanged_backup_is_read_once_and_not_rewritten() {
    let (store, generation) = Fixture::saved(b"payload");
    store.replace_backup_with(&generation).unwrap();
    let before = fs::metadata(store.backup()).unwrap().modified().unwrap();
    let reads = Rc::new(Cell::new(0));
    let count = Rc::clone(&reads);
    interfere(
        move |phase| {
            if phase == Phase::CapturePathResolved {
                count.set(count.get() + 1);
            }
        },
        || store.replace_backup_with(&generation),
    )
    .unwrap();
    assert_eq!(reads.get(), 1);
    let after = fs::metadata(store.backup()).unwrap().modified().unwrap();
    assert_eq!(after, before);
}

/// Every restore must fail the same way, whatever the review was based on.
fn for_each_review(mut test: impl FnMut(&Fixture, Review)) {
    for from_backup in [false, true] {
        let (store, _) = Fixture::backed_up(b"backup", b"current");
        let review = if from_backup {
            store.review_backup().unwrap()
        } else {
            store.review_payload(b"portable").unwrap()
        };
        test(&store, review);
    }
}

#[test]
fn a_failed_restore_keeps_rival_writes_and_can_be_reviewed_again() {
    for (suffix, change_primary) in [("", false), ("-journal", true)] {
        for_each_review(|store, review| {
            let original = store.primary();
            let bytes = fs::read(&original).unwrap();
            let hook_original = original.clone();
            let result = at(
                Phase::FreshGenerationStaged,
                move || {
                    let fresh = entries(hook_original.parent().unwrap())
                        .into_iter()
                        .find(|path| *path != hook_original)
                        .unwrap();
                    fs::write(files::family_member(&fresh, suffix), b"rival").unwrap();
                    if change_primary {
                        fs::write(&hook_original, b"rival primary").unwrap();
                    }
                },
                || store.restore(&review),
            );
            assert_eq!(kind(result), ErrorKind::Changed);
            assert_eq!(store.primary(), original);
            let rival = entries(original.parent().unwrap())
                .into_iter()
                .find(|path| fs::read(path).is_ok_and(|bytes| bytes == b"rival"))
                .unwrap();
            if change_primary {
                assert_eq!(fs::read(&original).unwrap(), b"rival primary");
                fs::write(&original, &bytes).unwrap();
            }
            store.restore(&review).unwrap();
            assert_eq!(store.payload(), review.payload());
            assert_eq!(fs::read(rival).unwrap(), b"rival");
        });
    }
}

#[test]
fn a_restore_checks_the_backup_again_after_staging() {
    for suffix in ["", "-wal"] {
        let (store, _) = Fixture::backed_up(b"backup", b"current");
        let review = store.review_backup().unwrap();
        let changed = files::family_member(&store.backup(), suffix);
        let hook_path = changed.clone();
        let result = at(
            Phase::FreshGenerationStaged,
            move || fs::write(&hook_path, b"rival").unwrap(),
            || store.restore(&review),
        );
        assert_eq!(kind(result), ErrorKind::Changed);
        assert_eq!(store.payload(), b"current");
        assert_eq!(entries(store.primary().parent().unwrap()).len(), 1);
        assert_eq!(fs::read(changed).unwrap(), b"rival");
    }
}

#[test]
fn a_restore_needs_a_copy_of_the_exact_selector_it_replaces() {
    for_each_review(|store, _| {
        let marker = store.primary_selector();
        let previous = store.primary();
        let previous_bytes = fs::read(&previous).unwrap();
        let reviewed = b"damaged selector";
        fs::write(&marker, reviewed).unwrap();
        let review = store.review_payload(b"portable").unwrap();
        let hook_marker = marker.clone();
        let result = interfere(
            move |phase| match phase {
                Phase::RestoreAdmitted => fs::write(&hook_marker, b"another").unwrap(),
                Phase::SelectorCaptured => fs::write(&hook_marker, reviewed).unwrap(),
                _ => {}
            },
            || store.restore(&review),
        );
        assert_eq!(kind(result), ErrorKind::Changed);
        assert_eq!(fs::read(&marker).unwrap(), reviewed);

        store.restore(&review).unwrap();
        assert_eq!(store.payload(), b"portable");
        assert_eq!(fs::read(previous).unwrap(), previous_bytes);
        let preserved = entries(&store.root().join("Recovery")).iter().any(|copy| {
            fs::read(copy.join(NATIVE.active_generation())).is_ok_and(|bytes| bytes == reviewed)
        });
        assert!(preserved);
    });
}

#[test]
fn a_rebuild_needs_a_copy_of_the_exact_selector_it_replaces() {
    let (store, generation) = Fixture::backed_up(b"previous", b"current");
    let marker = store.backup_selector();
    let previous = store.backup();
    fs::write(&marker, b"damaged selector").unwrap();
    let hook_marker = marker.clone();
    let result = interfere(
        move |phase| match phase {
            Phase::ReconstructionAdmitted => fs::write(&hook_marker, b"another").unwrap(),
            Phase::SelectorCaptured => fs::write(&hook_marker, b"damaged selector").unwrap(),
            _ => {}
        },
        || store.rebuild_backup(&generation),
    );
    assert_eq!(kind(result), ErrorKind::Changed);
    assert_eq!(fs::read(marker).unwrap(), b"damaged selector");
    assert_eq!(entries(&store.root().join(NATIVE.backups())), [previous]);
}

#[test]
fn an_oversized_backup_is_refused_before_it_is_read() {
    let (store, _) = Fixture::backed_up(b"backup", b"current");
    let backup = fs::OpenOptions::new()
        .write(true)
        .open(store.backup())
        .unwrap();
    backup.set_len(256 * 1024 * 1024 + 1).unwrap();
    assert_eq!(kind(store.review_backup()), ErrorKind::TooLarge);
    assert_eq!(store.payload(), b"current");
}

#[test]
fn a_recovery_copy_is_reused_but_never_repaired() {
    let (store, _) = Fixture::saved(b"payload");
    let primary = store.primary();
    corrupt(&primary);
    let first = store.load().unwrap_err();
    let second = store.load().unwrap_err();
    assert_preserved(&first, &primary);
    assert_eq!(first.recovery_directory(), second.recovery_directory());

    let copy = first
        .recovery_directory()
        .unwrap()
        .join(primary.file_name().unwrap());
    fs::write(&copy, b"modified").unwrap();
    let third = store.load().unwrap_err();
    assert_eq!(third.kind(), ErrorKind::Damaged);
    assert_eq!(third.recovery_directory(), None);
    assert_eq!(fs::read(&copy).unwrap(), b"modified");

    corrupt(&primary);
    fs::write(&primary, b"other damage").unwrap();
    let fourth = store.load().unwrap_err();
    assert_ne!(fourth.recovery_directory(), first.recovery_directory());
    assert_preserved(&fourth, &primary);
}

#[test]
fn ownership_is_claimed_only_in_an_empty_directory() {
    let root = tempfile::tempdir().unwrap();
    let marker = root.path().join("store-owner");
    for bytes in [b"".as_slice(), b"com.", b"foreign"] {
        fs::write(&marker, bytes).unwrap();
        assert_eq!(
            kind(files::publish_new(&marker, b"com.example")),
            ErrorKind::Io
        );
        assert_eq!(fs::read(&marker).unwrap(), bytes);
        assert_eq!(entries(root.path()), std::slice::from_ref(&marker));
    }
    fs::remove_file(&marker).unwrap();

    let options = Options::new(root.path(), "com.example");
    let lock = files::lock(root.path()).unwrap();
    fs::write(root.path().join("unclaimed"), b"keep").unwrap();
    assert_eq!(kind(Store::open(options.clone())), ErrorKind::Busy);
    drop(lock);
    assert_eq!(kind(Store::open(options)), ErrorKind::OwnerMismatch);
    assert!(!marker.exists());
    assert_eq!(fs::read(root.path().join("unclaimed")).unwrap(), b"keep");
}

#[cfg(unix)]
#[test]
fn a_failed_directory_sync_keeps_the_published_owner() {
    use std::os::unix::fs::PermissionsExt;
    let root = tempfile::tempdir().unwrap();
    let marker = root.path().join("store-owner");
    fs::set_permissions(root.path(), fs::Permissions::from_mode(0o300)).unwrap();
    let result = files::publish_new(&marker, b"v2:com.example");
    fs::set_permissions(root.path(), fs::Permissions::from_mode(0o700)).unwrap();
    assert_eq!(kind(result), ErrorKind::Io);
    let store = Store::open(Options::new(root.path(), "com.example")).unwrap();
    assert_eq!(store.load().unwrap(), None);
}

#[cfg(unix)]
#[test]
fn the_lock_ends_with_its_owner_despite_an_inherited_descriptor() {
    let root = tempfile::tempdir().unwrap();
    let lock = files::lock(root.path()).unwrap();
    let inherited = lock.inherit();
    assert_eq!(kind(files::existing_lock(root.path())), ErrorKind::Busy);
    drop(lock);
    let next = files::existing_lock(root.path()).unwrap();
    drop(inherited);
    assert_eq!(kind(files::existing_lock(root.path())), ErrorKind::Busy);
    drop(next);
}

#[cfg(windows)]
#[test]
fn published_files_are_not_marked_temporary() {
    use std::os::windows::fs::MetadataExt;
    use windows_sys::Win32::Storage::FileSystem::FILE_ATTRIBUTE_TEMPORARY;
    let (store, _) = Fixture::backed_up(b"backup", b"current");
    for path in [
        store.primary(),
        store.backup(),
        store.primary_selector(),
        store.backup_selector(),
        store.root().join("store-owner"),
    ] {
        let attributes = fs::metadata(path).unwrap().file_attributes();
        assert_eq!(attributes & FILE_ATTRIBUTE_TEMPORARY, 0);
    }
}

#[cfg(feature = "legacy-sqlite")]
mod migration {
    use super::*;
    use crate::legacy_fixture;

    const LEGACY: Layout = Layout::Legacy;
    const OWNER: &str = "com.example.fixture";

    fn legacy_store(payload: &[u8], backup: Option<&[u8]>) -> Fixture {
        let directory = tempfile::tempdir().unwrap();
        let root = directory.path();
        fs::write(root.join("store-owner"), OWNER).unwrap();
        let id = Uuid::new_v4().to_string();
        fs::create_dir(root.join("Generations")).unwrap();
        let path = root.join("Generations").join(LEGACY.snapshot_filename(&id));
        legacy_fixture::create(&path, OWNER, &Uuid::new_v4().to_string(), payload);
        fs::write(root.join("active-generation"), id).unwrap();
        if let Some(backup) = backup {
            fs::create_dir(root.join("Backups")).unwrap();
            let path = root.join("Backups/snapshot.sqlite");
            legacy_fixture::create(&path, OWNER, &Uuid::new_v4().to_string(), backup);
        }
        let store = Store::open(Options::new(root, OWNER)).unwrap();
        Fixture {
            _directory: directory,
            store,
        }
    }

    fn rewrite(path: &Path, payload: &[u8]) {
        let database = rusqlite::Connection::open(path).unwrap();
        legacy_fixture::write(&database, OWNER, &Uuid::new_v4().to_string(), payload);
    }

    #[test]
    fn an_interrupted_migration_continues_where_it_stopped() {
        for interrupted in [
            Phase::BeforeNativeOwnerPublication,
            Phase::FreshBackupStaged,
        ] {
            let store = legacy_store(b"current", Some(b"backup"));
            let generation = store.load().unwrap().unwrap().generation;
            let old_primary = store.primary();
            let old_backup = store.root().join("Backups/snapshot.sqlite");
            let old = [&old_primary, &old_backup].map(|path| fs::read(path).unwrap());
            let stopped = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                at(
                    interrupted,
                    || panic!("interrupted"),
                    || store.migrate_legacy(),
                )
            }));
            assert!(stopped.is_err());
            assert!(!store.backup_selector().exists());
            assert_eq!(store.payload(), b"current");

            store.migrate_legacy().unwrap();
            assert_eq!(store.layout().unwrap(), NATIVE);
            assert_eq!(store.load().unwrap().unwrap().generation, generation);
            assert_eq!(store.backup_payload(), b"backup");
            assert_eq!(entries(&store.root().join(NATIVE.backups())).len(), 1);
            assert_eq!(
                [old_primary, old_backup].map(|path| fs::read(path).unwrap()),
                old
            );
        }
    }

    #[test]
    fn a_migration_stops_if_an_old_program_still_writes() {
        let store = legacy_store(b"current", Some(b"backup"));
        let backup = store.root().join("Backups/snapshot.sqlite");
        let result = at(
            Phase::FreshBackupStaged,
            move || rewrite(&backup, b"late write"),
            || store.migrate_legacy(),
        );
        assert_eq!(kind(result), ErrorKind::Changed);
        assert!(!store.backup_selector().exists());
        let retained = store.read_snapshot("backup:snapshot").unwrap();
        assert_eq!(retained.snapshot.payload, b"late write");

        let store = legacy_store(b"current", None);
        let primary = store.primary();
        let selector = store.primary_selector();
        let result = at(
            Phase::BeforeNativeOwnerPublication,
            move || rewrite(&primary, b"late write"),
            || store.migrate_legacy(),
        );
        assert_eq!(kind(result), ErrorKind::Changed);
        assert_eq!(store.layout().unwrap(), LEGACY);
        let abandoned = fs::read(&selector).unwrap();
        assert_eq!(store.payload(), b"late write");
        store.migrate_legacy().unwrap();
        assert_eq!(store.payload(), b"late write");
        assert_ne!(fs::read(selector).unwrap(), abandoned);
    }

    #[test]
    fn a_rebuild_checks_a_legacy_backup_again_after_staging() {
        let store = legacy_store(b"current", Some(b"backup"));
        let generation = store.load().unwrap().unwrap().generation;
        let backup = store.root().join("Backups/snapshot.sqlite");
        let before = fs::read(&backup).unwrap();
        let sidecar = files::family_member(&backup, "-journal");
        let hook_sidecar = sidecar.clone();
        let result = at(
            Phase::FreshBackupStaged,
            move || fs::write(&hook_sidecar, []).unwrap(),
            || store.rebuild_backup(&generation),
        );
        assert_eq!(kind(result), ErrorKind::Changed);
        assert!(!store.backup_selector().exists());
        store.rebuild_backup(&generation).unwrap();
        assert_eq!(store.backup_payload(), b"current");
        assert_eq!(fs::read(backup).unwrap(), before);
        assert_eq!(fs::read(sidecar).unwrap(), b"");
    }
}

#[test]
fn snapshots_compare_by_generation_and_payload() {
    let (store, generation) = Fixture::saved(b"payload");
    let record = format::read(&store.primary(), &store.options).unwrap();
    let snapshot = Snapshot {
        generation,
        payload: b"payload".to_vec(),
    };
    assert!(record.matches(&snapshot));
}
