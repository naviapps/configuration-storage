use crate::*;
use configuration_storage::RecoveryCopy;
use std::process::{Command, Output};

fn run(action: &str, store: &Path, args: &[&str]) -> Output {
    Command::new(env!("CARGO_BIN_EXE_configuration-storage-migrate"))
        .arg(action)
        .arg(store)
        .arg(OWNER)
        .args(args)
        .output()
        .unwrap()
}

#[track_caller]
fn succeed(output: Output) -> String {
    assert!(output.status.success(), "{output:?}");
    String::from_utf8(output.stdout).unwrap()
}

#[track_caller]
fn fail(output: Output) {
    assert!(!output.status.success() && output.stdout.is_empty());
    assert!(!output.stderr.is_empty());
}

#[test]
fn a_legacy_store_can_be_upgraded_and_exported() {
    let directory = tempfile::tempdir().unwrap();
    let store = directory.path().join("store");
    let files = legacy::create_store(&store, b"current", Some(b"\0\xff backup"));
    let before = files.each_ref().map(|path| fs::read(path).unwrap());
    let list = || succeed(run("list", &store, &[]));
    assert_eq!(list().lines().count(), 2);
    succeed(run("upgrade", &store, &[]));
    succeed(run("upgrade", &store, &[]));
    assert_eq!(files.map(|path| fs::read(path).unwrap()), before);
    let listing = list();
    assert_eq!(listing.lines().count(), 4);

    for (source, payload) in [
        ("generation", &b"current"[..]),
        ("backup", b"\0\xff backup"),
    ] {
        let id = listing
            .lines()
            .map(|line| line.split('\t').collect::<Vec<_>>())
            .find(|row| row[2..] == [source, "true"])
            .unwrap()[1];
        assert!(id.starts_with("native:"));
        let output = directory.path().join(source);
        let args = [id, output.to_str().unwrap()];
        succeed(run("export", &store, &args));
        assert_eq!(RecoveryCopy::read(&output, 4096).unwrap().payload, payload);
        fs::write(&output, b"existing").unwrap();
        fail(run("export", &store, &args));
        assert_eq!(fs::read(output).unwrap(), b"existing");
    }
}

#[test]
fn a_listing_can_be_limited_and_continued() {
    let (store, _) = Fixture::backed_up(b"backup", b"current");
    let list = |args: &[&str]| run("list", store.directory(), args);
    let rows = succeed(list(&[]));
    let (generation, backup): (Vec<_>, Vec<_>) = rows
        .split_inclusive('\n')
        .partition(|row| row.ends_with("\tgeneration\ttrue\n"));
    assert_eq!((generation.len(), backup.len()), (1, 1));
    let id = generation[0].split('\t').nth(1).unwrap();
    assert_eq!(succeed(list(&["--source", "generation"])), generation[0]);
    assert_eq!(succeed(list(&["--source", "backup"])), backup[0]);
    assert_eq!(succeed(list(&["--source", "generation", id])), "");
    assert_eq!(succeed(list(&[id, "--source", "generation"])), "");
    fail(list(&["--source", "backup", id]));
    fail(list(&["--source", "unknown"]));
    fail(list(&["--source"]));

    fs::write(store.path("Backups"), b"obstacle").unwrap();
    assert_eq!(succeed(list(&["--source", "generation"])), generation[0]);
    fail(list(&[]));
}

#[test]
fn a_missing_store_is_not_created() {
    let directory = tempfile::tempdir().unwrap();
    for action in ["upgrade", "list", "unknown"] {
        fail(run(action, &directory.path().join("store"), &[]));
    }
    assert!(entries(directory.path()).is_empty());
}
