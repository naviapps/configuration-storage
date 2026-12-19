#[cfg(feature = "legacy-sqlite")]
#[path = "fixtures/legacy.rs"]
mod legacy;

use configuration_storage::{
    Configuration, ConfigurationStore, ErrorCode, MAXIMUM_CANDIDATES_PER_PAGE, Snapshot,
};
#[cfg(feature = "legacy-sqlite")]
use configuration_storage::{InitializedSnapshot, MAXIMUM_RAW_RECOVERY_BYTES};
#[cfg(feature = "legacy-sqlite")]
use std::io::{Read, Seek, SeekFrom, Write};
use std::{
    fs,
    path::{Path, PathBuf},
    time::{Duration, UNIX_EPOCH},
};
use uuid::Uuid;

const OWNER: &str = "candidate.tests";

fn configuration(root: &Path) -> Configuration {
    Configuration {
        directory: root.to_path_buf(),
        owner: OWNER.into(),
        maximum_payload_bytes: 4096,
    }
}

fn store(root: &Path) -> ConfigurationStore {
    ConfigurationStore::open(configuration(root)).unwrap()
}

#[cfg(feature = "legacy-sqlite")]
fn uninitialized_legacy(root: &Path) -> ConfigurationStore {
    fs::create_dir_all(root).unwrap();
    fs::write(root.join("store-owner"), OWNER).unwrap();
    fs::write(root.join("store.lock"), []).unwrap();
    ConfigurationStore::open_existing(configuration(root)).unwrap()
}

#[cfg(feature = "legacy-sqlite")]
fn legacy_fixture(
    root: &Path,
    payload: &[u8],
) -> (ConfigurationStore, String, InitializedSnapshot) {
    let store = uninitialized_legacy(root);
    let id = Uuid::new_v4().to_string();
    fs::create_dir(root.join("Generations")).unwrap();
    legacy::create(
        &path(root, &id),
        OWNER,
        &Uuid::new_v4().to_string(),
        payload,
    )
    .close()
    .unwrap();
    fs::write(root.join("active-generation"), &id).unwrap();
    let Snapshot::Initialized(saved) = store.load().unwrap() else {
        panic!("expected initialized store");
    };
    assert_eq!(saved.payload.as_slice(), payload);
    (store, id, saved)
}

fn selected(root: &Path) -> String {
    let stem = fs::read_to_string(root.join("active-generation-v2")).unwrap();
    format!("native:{stem}")
}

fn path(root: &Path, id: &str) -> PathBuf {
    match id.strip_prefix("native:") {
        Some(stem) => root.join("GenerationsV2").join(format!("{stem}.snapshot")),
        None => root.join("Generations").join(format!("{id}.sqlite")),
    }
}

fn native_backup_path(root: &Path, stem: &str) -> PathBuf {
    root.join("BackupsV2").join(format!("{stem}.snapshot"))
}
fn family(file: &Path) -> Vec<(PathBuf, Vec<u8>)> {
    ["", "-journal", "-wal", "-shm"]
        .into_iter()
        .filter_map(|suffix| {
            let path = file.with_file_name(format!(
                "{}{suffix}",
                file.file_name().unwrap().to_str().unwrap()
            ));
            path.exists()
                .then(|| (path.clone(), fs::read(path).unwrap()))
        })
        .collect()
}
fn unchanged(family: &[(PathBuf, Vec<u8>)]) {
    for (path, bytes) in family {
        assert_eq!(&fs::read(path).unwrap(), bytes);
    }
}

#[cfg(feature = "legacy-sqlite")]
fn rollback_journal(file: &Path, super_name: Option<&str>) -> Vec<u8> {
    let db = fs::read(file).unwrap();
    let encoded = u16::from_be_bytes(db[16..18].try_into().unwrap());
    let page = if encoded == 1 {
        65536
    } else {
        u32::from(encoded)
    };
    let magic = [0xd9, 0xd5, 0x05, 0xf9, 0x20, 0xa1, 0x63, 0xd7];
    let mut journal = Vec::from(magic);
    for value in [0, 0, db.len() as u32 / page, 512, page] {
        journal.extend_from_slice(&value.to_be_bytes());
    }
    journal.resize(512, 0);
    if let Some(name) = super_name {
        journal.extend_from_slice(&(0x40000000_u32 / page + 1).to_be_bytes());
        journal.extend_from_slice(name.as_bytes());
        journal.extend_from_slice(&(name.len() as u32).to_be_bytes());
        journal.extend_from_slice(&name.bytes().map(u32::from).sum::<u32>().to_be_bytes());
        journal.extend_from_slice(&magic);
    }
    journal
}

#[cfg(feature = "legacy-sqlite")]
#[test]
fn copied_standalone_rollback_recovery_preserves_the_original_journal() {
    let root = tempfile::tempdir().unwrap();
    let (writer, id, saved) = legacy_fixture(root.path(), b"accepted original");
    let file = path(root.path(), &id);
    let journal = file.with_file_name(format!("{id}.sqlite-journal"));
    fs::write(journal, rollback_journal(&file, None)).unwrap();
    let original = family(&file);
    assert_eq!(writer.read_snapshot_candidate(&id).unwrap().snapshot, saved);
    unchanged(&original);
}

#[cfg(feature = "legacy-sqlite")]
#[test]
fn live_and_copied_super_journal_references_are_refused_without_changing_evidence() {
    let root = tempfile::tempdir().unwrap();
    let store_root = root.path().join("store");
    let (writer, id, saved) = legacy_fixture(&store_root, b"accepted original");
    let file = path(&store_root, &id).canonicalize().unwrap();
    let external = root.path().join("attached-mj0000009aa");
    let journal = file.with_file_name(format!("{id}.sqlite-journal"));
    let external = external
        .parent()
        .unwrap()
        .canonicalize()
        .unwrap()
        .join(external.file_name().unwrap());
    let mut external_bytes = journal.to_str().unwrap().as_bytes().to_vec();
    external_bytes.push(0);
    fs::write(&external, &external_bytes).unwrap();
    let mut bytes = rollback_journal(&file, Some(external.to_str().unwrap()));
    for malformed_checksum in [false, true] {
        if malformed_checksum {
            let index = bytes.len() - 12;
            bytes[index] ^= 1;
        }
        fs::write(&journal, &bytes).unwrap();
        let original = family(&file);
        assert_eq!(
            writer.read_snapshot_candidate(&id).unwrap_err().code,
            ErrorCode::InvalidStoredData
        );
        let failure = writer.load().unwrap_err();
        assert_eq!(failure.code, ErrorCode::InvalidStoredData);
        let evidence = failure.recovery_directory.unwrap();
        assert_eq!(
            fs::read(evidence.join(journal.file_name().unwrap())).unwrap(),
            bytes
        );
        assert_eq!(
            writer
                .save(Some(saved.generation.as_str()), b"new edit")
                .unwrap_err()
                .code,
            ErrorCode::LegacyMigrationRequired
        );
        unchanged(&original);
        assert_eq!(fs::read(&external).unwrap(), external_bytes);
    }
}

#[test]
fn empty_inspection_does_not_initialize_or_select_data() {
    let root = tempfile::tempdir().unwrap();
    let writer = store(root.path());
    let page = writer.list_snapshot_candidates(64, None, None).unwrap();
    assert!(page.candidates.is_empty() && page.next_cursor.is_none());
    assert_eq!(
        writer
            .read_snapshot_candidate(&Uuid::new_v4().to_string())
            .unwrap_err()
            .code,
        ErrorCode::SnapshotCandidateMissing
    );
    assert_eq!(writer.load().unwrap(), Snapshot::Uninitialized);
    assert!(!root.path().join("GenerationsV2").exists());
    assert!(!root.path().join("Recovery").exists());
}

#[test]
fn summary_pages_advance_past_unreadable_and_rejected_candidates() {
    use configuration_storage::SnapshotCandidateSource::Generation;

    let root = tempfile::tempdir().unwrap();
    let writer = store(root.path());
    let saved = writer.save(None, b"application data").unwrap();
    let stored_id = selected(root.path());
    let stored_family = family(&path(root.path(), &stored_id));
    let unreadable_id = "native:00000000-0000-0000-0000-000000000000";
    let unreadable_path = path(root.path(), unreadable_id);
    fs::write(&unreadable_path, b"damaged database").unwrap();

    let first = writer
        .summarize_snapshot_candidates(1, None, Some(Generation), |_: &[u8]| -> Option<()> {
            panic!("unverified bytes reached the host")
        })
        .unwrap();
    assert!(first.entries.is_empty() && first.skipped);
    assert_eq!(first.next_cursor.as_deref(), Some(unreadable_id));

    let last = writer
        .summarize_snapshot_candidates(1, first.next_cursor.as_deref(), Some(Generation), |bytes| {
            assert_eq!(writer.load().unwrap(), Snapshot::Initialized(saved.clone()));
            Some(bytes.len())
        })
        .unwrap();
    let [entry] = last.entries.as_slice() else {
        panic!("expected one verified summary");
    };
    assert!(!last.skipped && last.next_cursor.is_none());
    assert_eq!(entry.id, stored_id);
    assert_eq!(entry.generation, saved.generation);
    assert_eq!(entry.summary, b"application data".len());

    let rejected = writer
        .summarize_snapshot_candidates::<()>(
            1,
            first.next_cursor.as_deref(),
            Some(Generation),
            |_| None,
        )
        .unwrap();
    assert!(rejected.entries.is_empty() && rejected.skipped);
    assert!(rejected.next_cursor.is_none());
    assert_eq!(selected(root.path()), stored_id);
    assert_eq!(fs::read(unreadable_path).unwrap(), b"damaged database");
    unchanged(&stored_family);
}

#[test]
fn retained_latest_bytes_can_be_reviewed_and_explicitly_restored_again() {
    use configuration_storage::SnapshotCandidateSource::{Backup, Generation};

    let root = tempfile::tempdir().unwrap();
    let writer = store(root.path());
    let first = writer.save(None, b"previous checkpoint").unwrap();
    checkpoint(&writer, first.generation.as_str()).unwrap();
    let latest = writer
        .save(Some(first.generation.as_str()), &[128, 0, 66, 254])
        .unwrap();
    let retained = selected(root.path());
    let original_path = path(root.path(), &retained);
    let original = family(&original_path);
    let before = writer.list_snapshot_candidates(64, None, None).unwrap();
    let generation_entries: Vec<_> = before
        .candidates
        .iter()
        .filter(|entry| entry.source == Generation)
        .collect();
    assert_eq!(generation_entries.len(), 1);
    assert_eq!(generation_entries[0].id, retained);
    assert_eq!(generation_entries[0].is_selected, Some(true));
    let backup = writer.read_backup().unwrap();
    let backup_entry = before
        .candidates
        .iter()
        .find(|entry| entry.source == Backup)
        .unwrap();
    let inspected_backup = writer.read_snapshot_candidate(&backup_entry.id).unwrap();
    assert_eq!(inspected_backup.source, Backup);
    assert_eq!(inspected_backup.is_selected, Some(true));
    assert_eq!(inspected_backup.snapshot, backup.snapshot);
    let restored = writer.restore_backup(&backup.token).unwrap();
    let current = selected(root.path());
    let page = writer.list_snapshot_candidates(64, None, None).unwrap();
    assert_eq!(page.candidates.len(), 3);
    assert_eq!(
        page.candidates
            .iter()
            .find(|x| x.id == retained)
            .unwrap()
            .is_selected,
        Some(false)
    );
    assert_eq!(
        page.candidates
            .iter()
            .find(|x| x.id == current)
            .unwrap()
            .is_selected,
        Some(true)
    );
    let timestamp = Duration::from_millis(1250);
    let file = fs::OpenOptions::new()
        .write(true)
        .open(&original_path)
        .unwrap();
    for (date, seconds) in [
        (UNIX_EPOCH - timestamp, -1.25),
        (UNIX_EPOCH - Duration::from_nanos(100), -1e-7),
        (UNIX_EPOCH, 0.0),
        (UNIX_EPOCH + Duration::from_nanos(200), 2e-7),
        (UNIX_EPOCH + timestamp, 1.25),
    ] {
        file.set_modified(date).unwrap();
        let candidate = writer.read_snapshot_candidate(&retained).unwrap();
        assert_eq!(candidate.snapshot, latest);
        assert_eq!(candidate.source, Generation);
        assert_eq!(candidate.id, retained);
        assert_eq!(candidate.is_selected, Some(false));
        assert_eq!(candidate.modified_at, seconds);
        assert_eq!(selected(root.path()), current);
        unchanged(&original);
    }
    assert_eq!(
        writer.load().unwrap(),
        Snapshot::Initialized(restored.clone())
    );
    assert_eq!(
        writer
            .save(Some(latest.generation.as_str()), b"stale writer")
            .unwrap_err()
            .code,
        ErrorCode::Conflict
    );
    let page = writer
        .summarize_snapshot_candidates(64, None, Some(Generation), |bytes| Some(bytes.len()))
        .unwrap()
        .entries;
    let entry = page.iter().find(|entry| entry.id == retained).unwrap();
    assert_eq!(
        writer
            .prepare_snapshot_candidate_restore(&entry.id, &entry.generation, 0.0)
            .unwrap_err()
            .code,
        ErrorCode::RestoreChanged
    );
    let review = writer
        .prepare_snapshot_candidate_restore(&entry.id, &entry.generation, entry.modified_at)
        .unwrap();
    assert_eq!(review.payload, latest.payload);
    assert_eq!(selected(root.path()), current);
    assert_eq!(
        writer.load().unwrap(),
        Snapshot::Initialized(restored.clone())
    );
    unchanged(&original);
    let recovered = writer
        .restore_snapshot(&review.payload, &review.token)
        .unwrap();
    assert_eq!(recovered.payload, latest.payload);
    assert_ne!(recovered.generation, latest.generation);
    assert_ne!(recovered.generation, restored.generation);
    assert_eq!(
        store(root.path()).load().unwrap(),
        Snapshot::Initialized(recovered.clone())
    );
    unchanged(&original);
}

#[test]
fn inspection_holds_the_read_bytes_without_advancing_a_writer_baseline() {
    let root = tempfile::tempdir().unwrap();
    let original_writer = store(root.path());
    let first = original_writer.save(None, &[1]).unwrap();
    let writer = store(root.path());
    let second = writer.save(Some(first.generation.as_str()), &[]).unwrap();
    let id = selected(root.path());
    let held = original_writer.read_snapshot_candidate(&id).unwrap();
    assert_eq!(held.snapshot, second);
    let generation = held.snapshot.generation.as_str();
    let review = original_writer
        .prepare_snapshot_candidate_restore(&id, generation, held.modified_at)
        .unwrap();
    assert!(review.payload.is_empty());
    assert_eq!(
        original_writer
            .save(Some(first.generation.as_str()), &[3])
            .unwrap_err()
            .code,
        ErrorCode::Conflict
    );
    let newer = writer.save(Some(second.generation.as_str()), &[4]).unwrap();
    let reread = original_writer.read_snapshot_candidate(&id).unwrap();
    assert_eq!(reread.id, held.id);
    assert_eq!(reread.snapshot, newer);
    assert_eq!(held.snapshot, second);
    assert_eq!(selected(root.path()), id);
    assert_eq!(
        original_writer
            .prepare_snapshot_candidate_restore(&id, generation, reread.modified_at)
            .unwrap_err()
            .code,
        ErrorCode::RestoreChanged
    );
    assert_eq!(
        original_writer
            .restore_snapshot(&review.payload, &review.token)
            .unwrap_err()
            .code,
        ErrorCode::RestoreChanged
    );
    assert_eq!(
        original_writer.load().unwrap(),
        Snapshot::Initialized(newer.clone())
    );
}

#[test]
fn missing_malformed_and_oversized_selectors_remain_unknown_without_adoption() {
    for marker in [None, Some(vec![0xff, 0]), Some(vec![b'x'; 4097])] {
        let root = tempfile::tempdir().unwrap();
        let writer = store(root.path());
        let saved = writer.save(None, b"accepted data").unwrap();
        let id = selected(root.path());
        let original = family(&path(root.path(), &id));
        let selector = root.path().join("active-generation-v2");
        if let Some(bytes) = &marker {
            fs::write(&selector, bytes).unwrap();
        } else {
            fs::remove_file(&selector).unwrap();
        }
        assert_eq!(
            writer.load().unwrap_err().code,
            ErrorCode::InvalidStoredData
        );
        let page = writer.list_snapshot_candidates(1, None, None).unwrap();
        assert_eq!(page.candidates[0].id, id);
        assert_eq!(page.candidates[0].is_selected, None);
        let read = writer.read_snapshot_candidate(&id).unwrap();
        assert_eq!(read.snapshot, saved);
        assert_eq!(read.is_selected, None);
        assert_eq!(fs::read(selector).ok(), marker);
        assert!(!root.path().join("Recovery").exists());
        unchanged(&original);
    }
}

#[test]
fn pagination_is_bounded_ordered_and_includes_only_regular_canonical_files() {
    let root = tempfile::tempdir().unwrap();
    let writer = store(root.path());
    fs::create_dir(root.path().join("Generations")).unwrap();
    let backups = root.path().join("Backups");
    fs::create_dir(&backups).unwrap();
    fs::write(root.path().join("active-backup"), "invalid selection").unwrap();
    let mut expected = Vec::new();
    for _ in 0..260 {
        let id = Uuid::new_v4().to_string();
        fs::write(path(root.path(), &id), []).unwrap();
        expected.push(id);
    }
    for id in [
        "b9000000-0000-0000-0000-000000000000",
        "baf00000-0000-0000-0000-000000000000",
    ] {
        fs::write(path(root.path(), id), []).unwrap();
        expected.push(id.to_owned());
        fs::write(backups.join(format!("{id}.sqlite")), []).unwrap();
        expected.push(format!("backup:{id}"));
    }
    fs::write(backups.join("snapshot.sqlite"), []).unwrap();
    expected.push("backup:snapshot".into());
    expected.sort();
    let ignored = root.path().join("Generations/unknown.sqlite");
    fs::write(&ignored, b"untouched").unwrap();
    fs::create_dir(path(root.path(), &Uuid::new_v4().to_string())).unwrap();
    let first = writer
        .list_snapshot_candidates(MAXIMUM_CANDIDATES_PER_PAGE, None, None)
        .unwrap();
    assert_eq!(first.candidates.len(), MAXIMUM_CANDIDATES_PER_PAGE);
    assert_eq!(first.next_cursor, Some(expected[255].clone()));
    let last = writer
        .list_snapshot_candidates(256, first.next_cursor.as_deref(), None)
        .unwrap();
    assert_eq!(
        last.candidates.iter().map(|x| &x.id).collect::<Vec<_>>(),
        expected[256..].iter().collect::<Vec<_>>()
    );
    assert!(last.next_cursor.is_none());
    let mut cursor = None;
    let mut seen = Vec::new();
    loop {
        let page = writer
            .list_snapshot_candidates(17, cursor.as_deref(), None)
            .unwrap();
        seen.extend(page.candidates.into_iter().map(|x| {
            assert_eq!(x.is_selected, None);
            x.id
        }));
        cursor = page.next_cursor;
        if cursor.is_none() {
            break;
        }
    }
    assert_eq!(seen, expected);
    let exhausted = writer
        .list_snapshot_candidates(1, expected.last().map(String::as_str), None)
        .unwrap();
    assert!(exhausted.candidates.is_empty() && exhausted.next_cursor.is_none());
    assert_eq!(fs::read(ignored).unwrap(), b"untouched");
    assert_eq!(
        writer
            .save(None, b"must not adopt unselected data")
            .unwrap_err()
            .code,
        ErrorCode::InvalidStoredData
    );
}

#[test]
fn invalid_ids_limits_and_missing_files_never_escape_the_managed_directory() {
    let root = tempfile::tempdir().unwrap();
    let writer = store(root.path());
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
        assert_eq!(
            writer.read_snapshot_candidate(id).unwrap_err().code,
            ErrorCode::InvalidConfiguration
        );
        assert_eq!(
            writer
                .list_snapshot_candidates(64, Some(id), None)
                .unwrap_err()
                .code,
            ErrorCode::InvalidConfiguration
        );
    }
    for limit in [0, 257, usize::MAX] {
        assert_eq!(
            writer
                .list_snapshot_candidates(limit, None, None)
                .unwrap_err()
                .code,
            ErrorCode::InvalidConfiguration
        );
    }
    let saved = writer.save(None, b"accepted").unwrap();
    let id = selected(root.path());
    fs::remove_file(path(root.path(), &id)).unwrap();
    assert_eq!(
        writer.read_snapshot_candidate(&id).unwrap_err().code,
        ErrorCode::SnapshotCandidateMissing
    );
    assert!(!root.path().join("Recovery").exists());
    assert_eq!(saved.payload, b"accepted");
}

#[cfg(feature = "legacy-sqlite")]
#[test]
fn corrupt_foreign_and_future_candidates_do_not_poison_other_references() {
    let root = tempfile::tempdir().unwrap();
    let (writer, id, saved) = legacy_fixture(root.path(), b"accepted");
    let active = path(root.path(), &id);
    for (kind, expected) in [
        ("corrupt", ErrorCode::InvalidStoredData),
        ("foreign", ErrorCode::OwnerMismatch),
        ("future", ErrorCode::UnsupportedFormatVersion),
    ] {
        let id = Uuid::new_v4().to_string();
        let file = path(root.path(), &id);
        fs::copy(&active, &file).unwrap();
        if kind == "corrupt" {
            fs::write(&file, b"not SQLite").unwrap();
        } else {
            let db = rusqlite::Connection::open(&file).unwrap();
            db.execute_batch(if kind == "foreign" {
                "UPDATE store_state SET owner='other.owner'"
            } else {
                "PRAGMA user_version=2"
            })
            .unwrap();
        }
        let original = family(&file);
        assert!(
            writer
                .list_snapshot_candidates(64, None, None)
                .unwrap()
                .candidates
                .iter()
                .any(|x| x.id == id)
        );
        assert_eq!(
            writer.read_snapshot_candidate(&id).unwrap_err().code,
            expected
        );
        unchanged(&original);
        assert_eq!(writer.load().unwrap(), Snapshot::Initialized(saved.clone()));
    }
    assert!(!root.path().join("Recovery").exists());
}

#[cfg(feature = "legacy-sqlite")]
#[test]
fn inspection_reads_committed_wal_without_touching_any_original_family_member() {
    let root = tempfile::tempdir().unwrap();
    let (writer, id, _) = legacy_fixture(root.path(), b"old");
    let file = path(root.path(), &id);
    let db = rusqlite::Connection::open(&file).unwrap();
    db.execute_batch("PRAGMA journal_mode=WAL; PRAGMA wal_autocheckpoint=0;")
        .unwrap();
    let payload = b"committed WAL payload";
    db.execute(
        "UPDATE store_state SET payload=?1,digest=?2,generation=?3",
        rusqlite::params![
            payload,
            legacy::checksum(payload),
            Uuid::new_v4().to_string()
        ],
    )
    .unwrap();
    let original = family(&file);
    assert!(
        original
            .iter()
            .any(|(p, _)| p.to_string_lossy().ends_with("-wal"))
    );
    let read = writer.read_snapshot_candidate(&id).unwrap();
    assert_eq!(read.snapshot.payload.as_slice(), payload.as_slice());
    unchanged(&original);
    assert!(!root.path().join("Recovery").exists());
    db.close().unwrap();
}

#[cfg(feature = "legacy-sqlite")]
#[test]
fn oversized_raw_main_or_combined_family_is_rejected_before_materialization() {
    for (oversized_main, size) in [
        (true, MAXIMUM_RAW_RECOVERY_BYTES + 1),
        (false, MAXIMUM_RAW_RECOVERY_BYTES),
    ] {
        let root = tempfile::tempdir().unwrap();
        let (writer, id, _) = legacy_fixture(root.path(), b"accepted");
        let file = path(root.path(), &id);
        let original = fs::read(&file).unwrap();
        let target = if oversized_main {
            file.clone()
        } else {
            file.with_file_name(format!("{id}.sqlite-wal"))
        };
        let mut oversized = fs::OpenOptions::new()
            .read(true)
            .write(true)
            .create(true)
            .truncate(false)
            .open(&target)
            .unwrap();
        oversized.set_len(size).unwrap();
        if !oversized_main {
            oversized.write_all(&[42]).unwrap();
        }
        oversized.seek(SeekFrom::End(-1)).unwrap();
        oversized.write_all(&[254]).unwrap();
        drop(oversized);
        assert_eq!(
            writer.read_snapshot_candidate(&id).unwrap_err().code,
            ErrorCode::RawRecoveryLimitExceeded
        );
        let mut oversized = fs::File::open(&target).unwrap();
        assert_eq!(oversized.metadata().unwrap().len(), size);
        let mut sentinel = [0];
        oversized.seek(SeekFrom::End(-1)).unwrap();
        oversized.read_exact(&mut sentinel).unwrap();
        assert_eq!(sentinel, [254]);
        if !oversized_main {
            oversized.rewind().unwrap();
            oversized.read_exact(&mut sentinel).unwrap();
            assert_eq!(sentinel, [42]);
            assert_eq!(fs::read(&file).unwrap(), original);
        }
        assert_eq!(
            fs::read_to_string(root.path().join("active-generation")).unwrap(),
            id
        );
        assert!(!root.path().join("Recovery").exists());
    }
}

#[test]
fn inspection_obeys_the_existing_root_lock() {
    let root = tempfile::tempdir().unwrap();
    let writer = store(root.path());
    let saved = writer.save(None, b"accepted").unwrap();
    let id = selected(root.path());
    let candidate = writer.read_snapshot_candidate(&id).unwrap();
    let lock = fs::OpenOptions::new()
        .read(true)
        .write(true)
        .open(root.path().join("store.lock"))
        .unwrap();
    lock.lock().unwrap();
    assert_eq!(
        writer
            .list_snapshot_candidates(64, None, None)
            .unwrap_err()
            .code,
        ErrorCode::Busy
    );
    assert_eq!(
        writer.read_snapshot_candidate(&id).unwrap_err().code,
        ErrorCode::Busy
    );
    assert_eq!(
        writer
            .prepare_snapshot_candidate_restore(
                &id,
                saved.generation.as_str(),
                candidate.modified_at,
            )
            .unwrap_err()
            .code,
        ErrorCode::Busy
    );
}

#[cfg(target_os = "macos")]
#[test]
fn read_only_existing_lock_keeps_managed_inspection_available_and_exclusive() {
    use configuration_storage::SnapshotCandidateSource::{Backup, Generation};
    use std::{
        io::{ErrorKind, Write},
        os::unix::fs::{MetadataExt, PermissionsExt},
    };

    // SAFETY: geteuid takes no pointers and has no side effects.
    assert_ne!(
        unsafe { libc::geteuid() },
        0,
        "This fixture requires a non-root user"
    );
    let root = tempfile::tempdir().unwrap();
    let writer = store(root.path());
    let configuration = writer.configuration().clone();
    let older = writer.save(None, b"checkpoint fixture").unwrap();
    let backup = checkpoint(&writer, older.generation.as_str()).unwrap();
    let saved = writer
        .save(Some(older.generation.as_str()), b"current fixture")
        .unwrap();
    let active = selected(root.path());
    let checkpoint = fs::read_to_string(root.path().join("active-backup-v2")).unwrap();
    drop(writer);

    let lock_path = root.path().join("store.lock");
    let mut existing_writer = fs::OpenOptions::new()
        .read(true)
        .write(true)
        .open(&lock_path)
        .unwrap();
    existing_writer.write_all(b"lock fixture sentinel").unwrap();
    fs::set_permissions(&lock_path, fs::Permissions::from_mode(0o400)).unwrap();
    let denied = fs::OpenOptions::new()
        .read(true)
        .write(true)
        .open(&lock_path)
        .expect_err("Fixture must reject a new writable lock descriptor");
    assert_eq!(denied.kind(), ErrorKind::PermissionDenied);

    let identity = |file: &str| {
        let file = root.path().join(file);
        let metadata = fs::symlink_metadata(&file).unwrap();
        assert!(metadata.is_file());
        (
            fs::read(file).unwrap(),
            metadata.dev(),
            metadata.ino(),
            metadata.mode() & 0o7777,
        )
    };
    let markers = [
        "store.lock",
        "store-owner",
        "active-generation-v2",
        "active-backup-v2",
    ];
    let before = markers.map(identity);
    assert_eq!(before[0].3, 0o400);
    let database_families = || {
        let mut files = family(&path(root.path(), &active));
        files.extend(family(&native_backup_path(root.path(), &checkpoint)));
        files
    };
    let original_families = database_families();

    ConfigurationStore::open(configuration.clone()).unwrap();
    let reopened =
        ConfigurationStore::open_existing(configuration.clone()).unwrap_or_else(|error| {
            panic!("A readable existing lock must allow existing-store admission: {error:?}")
        });
    let checkpoint_id = format!("native:backup:{checkpoint}");
    for (source, id, expected) in [
        (Generation, active.as_str(), &saved),
        (Backup, checkpoint_id.as_str(), &backup.snapshot),
    ] {
        let page = reopened
            .list_snapshot_candidates(8, None, Some(source))
            .unwrap();
        let [entry] = page.candidates.as_slice() else {
            panic!("Expected exactly one candidate in {source:?}");
        };
        assert!(page.next_cursor.is_none());
        assert_eq!(entry.id, id);
        assert_eq!(entry.is_selected, Some(true));
        assert_eq!(
            &reopened.read_snapshot_candidate(id).unwrap().snapshot,
            expected
        );
    }

    existing_writer.try_lock().unwrap();
    assert_eq!(
        ConfigurationStore::open(configuration).err().unwrap().code,
        ErrorCode::Busy
    );
    assert_eq!(
        reopened
            .list_snapshot_candidates(8, None, Some(Generation))
            .unwrap_err()
            .code,
        ErrorCode::Busy
    );
    assert_eq!(
        reopened.read_snapshot_candidate(&active).unwrap_err().code,
        ErrorCode::Busy
    );
    drop(existing_writer);
    assert_eq!(
        reopened.read_snapshot_candidate(&active).unwrap().snapshot,
        saved
    );
    assert_eq!(markers.map(identity), before);
    assert_eq!(database_families(), original_families);
}

#[cfg(unix)]
#[test]
fn candidate_links_are_omitted_and_rejected_without_following_their_target() {
    let root = tempfile::tempdir().unwrap();
    let writer = store(root.path());
    writer.save(None, b"accepted").unwrap();
    let id = selected(root.path());
    let file = path(root.path(), &id);
    let bytes = fs::read(&file).unwrap();
    let linked = format!("native:{}", Uuid::new_v4());
    std::os::unix::fs::symlink(&file, path(root.path(), &linked)).unwrap();
    assert!(
        !writer
            .list_snapshot_candidates(64, None, None)
            .unwrap()
            .candidates
            .iter()
            .any(|x| x.id == linked)
    );
    assert_eq!(
        writer.read_snapshot_candidate(&linked).unwrap_err().code,
        ErrorCode::InvalidStoredData
    );
    assert_eq!(fs::read(file).unwrap(), bytes);
}

#[test]
fn retained_backup_can_restore_when_primary_and_selected_backup_are_damaged() {
    use configuration_storage::SnapshotCandidateSource::{Backup, Generation};

    let root = tempfile::tempdir().unwrap();
    let writer = store(root.path());
    let a = writer.save(None, b"retained A").unwrap();
    checkpoint(&writer, a.generation.as_str()).unwrap();
    let marker = root.path().join("active-backup-v2");
    let old_stem = fs::read_to_string(&marker).unwrap();
    let old_backup = native_backup_path(root.path(), &old_stem);
    let b = writer
        .save(Some(a.generation.as_str()), b"current B")
        .unwrap();
    let generation = b.generation.as_str();
    let review = writer.prepare_backup_rebuild(generation).unwrap();
    writer.rebuild_backup(generation, &review).unwrap();
    let new_stem = fs::read_to_string(&marker).unwrap();
    assert_ne!(new_stem, old_stem);
    let damaged_backup = native_backup_path(root.path(), &new_stem);
    let damaged_primary = path(root.path(), &selected(root.path()));
    fs::write(&damaged_backup, b"damaged backup").unwrap();
    fs::write(&damaged_primary, b"damaged primary").unwrap();
    // A duplicate UUID across managed locations must not alias either file.
    let duplicate_generation = format!("native:{old_stem}");
    fs::copy(&damaged_primary, path(root.path(), &duplicate_generation)).unwrap();
    let original = family(&old_backup);
    assert!(writer.read_backup().is_err());

    let mut cursor = None;
    let mut candidates = Vec::new();
    loop {
        let page = writer
            .list_snapshot_candidates(1, cursor.as_deref(), None)
            .unwrap();
        candidates.extend(page.candidates);
        cursor = page.next_cursor;
        if cursor.is_none() {
            break;
        }
    }
    assert_eq!(candidates.len(), 4);
    assert!(candidates.windows(2).all(|pair| pair[0].id < pair[1].id));
    assert!(
        candidates
            .iter()
            .any(|c| c.id == duplicate_generation && c.source == Generation)
    );
    let old = candidates
        .iter()
        .find(|c| c.source == Backup && c.is_selected == Some(false))
        .unwrap();
    let recovered = writer.read_snapshot_candidate(&old.id).unwrap();
    assert_eq!(recovered.source, Backup);
    assert_eq!(recovered.snapshot, a);
    assert_eq!(recovered.is_selected, Some(false));
    let review = writer
        .prepare_snapshot_candidate_restore(
            &old.id,
            recovered.snapshot.generation.as_str(),
            recovered.modified_at,
        )
        .unwrap();
    let restored = writer
        .restore_snapshot(&review.payload, &review.token)
        .unwrap();
    assert_eq!(
        writer.load().unwrap(),
        Snapshot::Initialized(restored.clone())
    );
    assert_eq!(restored.payload, review.payload);
    assert_eq!(family(&old_backup), original);
    assert_eq!(fs::read(&damaged_primary).unwrap(), b"damaged primary");
    assert_eq!(fs::read(&damaged_backup).unwrap(), b"damaged backup");
    assert_eq!(fs::read_to_string(&marker).unwrap(), new_stem);
}

#[cfg(feature = "legacy-sqlite")]
#[test]
fn fixed_name_backup_remains_inspectable_after_rebuild_and_selector_damage() {
    use configuration_storage::SnapshotCandidateSource::Backup;

    let root = tempfile::tempdir().unwrap();
    let (writer, id, saved) = legacy_fixture(root.path(), b"legacy bytes");
    writer.migrate_legacy().unwrap();
    let marker = root.path().join("active-backup-v2");
    let directory = root.path().join("Backups");
    fs::create_dir(&directory).unwrap();
    let legacy = directory.join("snapshot.sqlite");
    fs::copy(path(root.path(), &id), &legacy).unwrap();
    let original = family(&legacy);
    let page = writer.list_snapshot_candidates(64, None, None).unwrap();
    let reference = page.candidates.iter().find(|c| c.source == Backup).unwrap();
    assert_eq!(reference.is_selected, Some(true));
    let primary = writer
        .save(Some(saved.generation.as_str()), b"native bytes")
        .unwrap();
    assert_eq!(writer.read_backup().unwrap().snapshot, saved);
    assert_eq!(
        writer
            .read_snapshot_candidate(&reference.id)
            .unwrap()
            .is_selected,
        Some(true)
    );
    let generation = primary.generation.as_str();
    let token = writer.prepare_backup_rebuild(generation).unwrap();
    writer.rebuild_backup(generation, &token).unwrap();
    assert_eq!(
        writer
            .read_snapshot_candidate(&reference.id)
            .unwrap()
            .is_selected,
        Some(false)
    );
    for marker_bytes in [None, Some(b"../untrusted".as_slice())] {
        match marker_bytes {
            Some(bytes) => fs::write(&marker, bytes).unwrap(),
            None => fs::remove_file(&marker).unwrap(),
        }
        let candidate = writer.read_snapshot_candidate(&reference.id).unwrap();
        assert_eq!(candidate.snapshot, saved);
        assert_eq!(candidate.is_selected, None);
        let page = writer.list_snapshot_candidates(64, None, None).unwrap();
        assert!(
            page.candidates
                .iter()
                .filter(|c| c.source == Backup)
                .all(|c| c.is_selected.is_none())
        );
        assert!(
            page.candidates
                .iter()
                .any(|c| c.source != Backup && c.is_selected == Some(true))
        );
    }
    assert_eq!(family(&legacy), original);
}

#[cfg(feature = "legacy-sqlite")]
#[test]
fn migration_exposes_verified_history_through_one_ordered_cursor() {
    use configuration_storage::SnapshotCandidateSource::Generation;

    let root = tempfile::tempdir().unwrap();
    let (writer, old_id, old_snapshot) = legacy_fixture(root.path(), &[0, 128, 255]);
    let original = family(&path(root.path(), &old_id));
    let old_generation = old_snapshot.generation.as_str();
    let old_candidate = writer.read_snapshot_candidate(&old_id).unwrap();
    let held_review = writer
        .prepare_snapshot_candidate_restore(&old_id, old_generation, old_candidate.modified_at)
        .unwrap();

    let premature = format!("native:{old_id}");
    let premature_path = path(root.path(), &premature);
    fs::create_dir(premature_path.parent().unwrap()).unwrap();
    fs::write(&premature_path, b"uncommitted candidate").unwrap();
    let before = writer
        .list_snapshot_candidates(8, None, Some(Generation))
        .unwrap();
    let [legacy] = before.candidates.as_slice() else {
        panic!("only legacy history is visible before the format switch");
    };
    assert_eq!(legacy.id, old_id);
    assert_eq!(legacy.is_selected, Some(true));
    assert_eq!(
        writer.read_snapshot_candidate(&premature).unwrap_err().code,
        ErrorCode::SnapshotCandidateMissing
    );
    fs::remove_file(premature_path).unwrap();

    writer.migrate_legacy().unwrap();
    let newer = writer.save(Some(old_generation), b"native edit").unwrap();
    let first = writer
        .list_snapshot_candidates(1, None, Some(Generation))
        .unwrap();
    let [legacy] = first.candidates.as_slice() else {
        panic!("one legacy candidate precedes the native candidate");
    };
    assert_eq!(legacy.id, old_id);
    assert_eq!(legacy.is_selected, Some(false));
    assert_eq!(first.next_cursor.as_deref(), Some(old_id.as_str()));
    let second = writer
        .list_snapshot_candidates(1, first.next_cursor.as_deref(), Some(Generation))
        .unwrap();
    let [native] = second.candidates.as_slice() else {
        panic!("one native candidate follows the legacy candidate");
    };
    assert_eq!(native.id, selected(root.path()));
    assert_eq!(native.is_selected, Some(true));
    assert!(second.next_cursor.is_none());
    assert_eq!(
        writer.read_snapshot_candidate(&native.id).unwrap().snapshot,
        newer
    );
    assert_eq!(
        writer
            .restore_snapshot(&held_review.payload, &held_review.token)
            .unwrap_err()
            .code,
        ErrorCode::RestoreChanged
    );

    let retained = writer.read_snapshot_candidate(&old_id).unwrap();
    assert_eq!(retained.snapshot, old_snapshot);
    assert_eq!(retained.is_selected, Some(false));
    let review = writer
        .prepare_snapshot_candidate_restore(&old_id, old_generation, retained.modified_at)
        .unwrap();
    let restored = writer
        .restore_snapshot(&review.payload, &review.token)
        .unwrap();
    assert_eq!(restored.payload, old_snapshot.payload);
    assert_ne!(restored.generation, old_snapshot.generation);
    assert_ne!(restored.generation, newer.generation);
    assert_eq!(
        store(root.path()).load().unwrap(),
        Snapshot::Initialized(restored.clone())
    );
    unchanged(&original);
}

#[cfg(any(unix, windows))]
#[test]
fn unreadable_selector_is_advisory_only_for_candidate_inspection() {
    use configuration_storage::SnapshotCandidateSource::{Backup, Generation};

    for (marker_name, source) in [
        ("active-backup-v2", Backup),
        ("active-generation-v2", Generation),
    ] {
        let root = tempfile::tempdir().unwrap();
        let writer = store(root.path());
        let saved = writer.save(None, b"verified candidate").unwrap();
        checkpoint(&writer, saved.generation.as_str()).unwrap();
        let marker = root.path().join(marker_name);
        let bytes = fs::read(&marker).unwrap();

        #[cfg(unix)]
        let original_permissions = {
            use std::os::unix::fs::PermissionsExt;
            let original = fs::metadata(&marker).unwrap().permissions();
            fs::set_permissions(&marker, fs::Permissions::from_mode(0o000)).unwrap();
            original
        };
        #[cfg(windows)]
        let exclusive = {
            use std::os::windows::fs::OpenOptionsExt;
            fs::OpenOptions::new()
                .read(true)
                .share_mode(0)
                .open(&marker)
                .unwrap()
        };
        assert!(fs::read(&marker).is_err());

        let result = writer.list_snapshot_candidates(64, None, None);
        let candidate = result
            .as_ref()
            .ok()
            .and_then(|page| page.candidates.iter().find(|entry| entry.source == source))
            .map(|entry| writer.read_snapshot_candidate(&entry.id));
        let strict = if source == Backup {
            writer.read_backup().map(|_| ())
        } else {
            writer.prepare_restore(b"replacement").map(|_| ())
        };
        #[cfg(unix)]
        fs::set_permissions(&marker, original_permissions).unwrap();
        #[cfg(windows)]
        drop(exclusive);

        let page = result.unwrap();
        assert_eq!(page.candidates.len(), 2);
        assert_eq!(
            page.candidates
                .iter()
                .find(|entry| entry.source == source)
                .unwrap()
                .is_selected,
            None
        );
        assert_eq!(
            page.candidates
                .iter()
                .find(|entry| entry.source != source)
                .unwrap()
                .is_selected,
            Some(true)
        );
        let candidate = candidate.unwrap().unwrap();
        assert_eq!(candidate.is_selected, None);
        assert_eq!(candidate.snapshot, saved);
        assert_eq!(strict.unwrap_err().code, ErrorCode::IoFailure);
        assert_eq!(fs::read(marker).unwrap(), bytes);
    }
}

#[test]
fn scoped_catalog_pages_validate_cursors_and_isolate_other_directories() {
    use configuration_storage::SnapshotCandidateSource::{Backup, Generation};

    let root = tempfile::tempdir().unwrap();
    let writer = store(root.path());
    writer.save(None, b"verified generation").unwrap();
    let generations = root.path().join("GenerationsV2");
    let backups = root.path().join("Backups");
    fs::create_dir(&backups).unwrap();
    fs::write(backups.join("snapshot.sqlite"), b"candidate only").unwrap();
    fs::write(
        backups.join(format!("{}.sqlite", Uuid::new_v4())),
        b"candidate only",
    )
    .unwrap();
    for source in [Generation, Backup] {
        let first = writer
            .list_snapshot_candidates(1, None, Some(source))
            .unwrap();
        assert_eq!(first.candidates[0].source, source);
        let next = first.next_cursor.as_deref();
        if source == Backup {
            let next = next.unwrap();
            let second = writer
                .list_snapshot_candidates(1, Some(next), Some(source))
                .unwrap();
            assert_eq!(second.candidates[0].source, source);
            assert_ne!(second.candidates[0].id, next);
            assert!(second.next_cursor.is_none());
            assert_eq!(
                writer
                    .list_snapshot_candidates(1, Some(next), Some(Generation))
                    .unwrap_err()
                    .code,
                ErrorCode::InvalidConfiguration
            );
        } else {
            assert!(next.is_none());
            assert_eq!(
                writer
                    .list_snapshot_candidates(1, Some(&first.candidates[0].id), Some(Backup))
                    .unwrap_err()
                    .code,
                ErrorCode::InvalidConfiguration
            );
        }
    }

    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let original = fs::metadata(&backups).unwrap().permissions();
        fs::set_permissions(&backups, fs::Permissions::from_mode(0o300)).unwrap();
        let all = writer.list_snapshot_candidates(64, None, None);
        let generation = writer.list_snapshot_candidates(64, None, Some(Generation));
        let backup = writer.list_snapshot_candidates(64, None, Some(Backup));
        fs::set_permissions(&backups, original).unwrap();
        assert_eq!(all.unwrap_err().code, ErrorCode::IoFailure);
        assert_eq!(backup.unwrap_err().code, ErrorCode::IoFailure);
        assert_eq!(generation.unwrap().candidates.len(), 1);
    }

    // A malformed managed directory must not masquerade as an empty catalog.
    for (directory, healthy, broken, count) in [
        (&backups, Generation, Backup, 1),
        (&generations, Backup, Generation, 2),
    ] {
        let retained = root.path().join("retained-directory");
        fs::rename(directory, &retained).unwrap();
        fs::write(directory, b"preserve this obstruction").unwrap();
        assert_eq!(
            writer
                .list_snapshot_candidates(64, None, Some(healthy))
                .unwrap()
                .candidates
                .len(),
            count
        );
        for source in [None, Some(broken)] {
            assert_eq!(
                writer
                    .list_snapshot_candidates(64, None, source)
                    .unwrap_err()
                    .code,
                ErrorCode::InvalidStoredData
            );
        }
        assert_eq!(fs::read(directory).unwrap(), b"preserve this obstruction");
        fs::remove_file(directory).unwrap();
        fs::rename(retained, directory).unwrap();
    }
}

// Most fixtures need a reviewed healthy checkpoint; race tests pass captured tokens explicitly.
fn checkpoint(
    store: &ConfigurationStore,
    generation: &str,
) -> Result<configuration_storage::BackupSnapshot, configuration_storage::Failure> {
    let preparation = store.prepare_backup(generation)?;
    store.create_backup(generation, &preparation.token)
}
