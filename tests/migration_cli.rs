#![cfg(feature = "legacy-sqlite")]

#[path = "../fixtures/consumers/rust/migration_export.rs"]
mod migration_export;

use configuration_storage::{Configuration, ConfigurationStore, SnapshotCandidateSource};
use std::{fs, path::Path, process::Command};

#[test]
fn upgrades_and_exports_selected_snapshots() -> Result<(), Box<dyn std::error::Error>> {
    let fixture = tempfile::tempdir()?;
    let executable = Path::new(env!("CARGO_BIN_EXE_configuration-storage-migrate"));
    migration_export::verify_migration(fixture.path(), executable)
}

#[test]
fn lists_one_source_when_the_other_catalog_is_unavailable() {
    let fixture = tempfile::tempdir().unwrap();
    let root = fixture.path().join("store");
    let owner = "scope.tests";
    let store = ConfigurationStore::open(Configuration {
        directory: root.clone(),
        owner: owner.into(),
        maximum_payload_bytes: 4096,
    })
    .unwrap();
    let saved = store.save(None, b"accepted payload").unwrap();
    let preparation = store.prepare_backup(&saved.generation).unwrap();
    store
        .create_backup(&saved.generation, &preparation.token)
        .unwrap();
    let page = store.list_snapshot_candidates(2, None, None).unwrap();
    let candidate_id = |source| {
        page.candidates
            .iter()
            .find(|entry| entry.source == source)
            .unwrap()
            .id
            .as_str()
    };
    let primary = candidate_id(SnapshotCandidateSource::Generation);
    let backup = candidate_id(SnapshotCandidateSource::Backup);
    let list = |args: &[&str]| {
        Command::new(env!("CARGO_BIN_EXE_configuration-storage-migrate"))
            .arg("list")
            .arg(&root)
            .args([owner, "4096"])
            .args(args)
            .output()
            .unwrap()
    };
    let assert_listing = |args: &[&str], expected: &str| {
        let output = list(args);
        assert!(output.status.success(), "list {args:?} failed: {output:?}");
        assert_eq!(output.stdout, expected.as_bytes());
    };
    let primary_row = format!("candidate\t{primary}\tgeneration\ttrue\n");
    assert_listing(&["--source", "generation"], &primary_row);
    assert_listing(
        &["--source", "backup"],
        &format!("candidate\t{backup}\tbackup\ttrue\n"),
    );
    assert_listing(&["--source", "generation", primary], "");
    assert_listing(&[primary, "--source", "generation"], "");
    assert_listing(&[primary.max(backup)], "");
    for invalid in [
        &["--source", "backup", primary][..],
        &["--source", "unknown"],
        &["--source"],
    ] {
        let output = list(invalid);
        assert!(!output.status.success());
        assert!(output.stdout.is_empty());
    }

    // Native stores also check for retained legacy backups in this directory.
    let obstruction = root.join("Backups");
    fs::write(&obstruction, b"preserve this obstruction").unwrap();
    assert_listing(&["--source", "generation"], &primary_row);
    for args in [&[][..], &["--source", "backup"]] {
        let output = list(args);
        assert!(!output.status.success());
        assert!(output.stdout.is_empty());
    }
    assert_eq!(fs::read(obstruction).unwrap(), b"preserve this obstruction");
}
