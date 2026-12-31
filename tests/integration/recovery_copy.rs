use crate::*;
use configuration_storage::{MAX_PAYLOAD_BYTES, RecoveryCopy, RecoveryDestination};
use std::time::{Duration, UNIX_EPOCH};

fn destination(directory: &Path) -> RecoveryDestination {
    let protected = directory.join("store");
    RecoveryDestination::resolve(&protected, &directory.join("copy"), false).unwrap()
}

fn write(destination: &RecoveryDestination, payload: &[u8]) -> Result<(), Error> {
    destination.write(payload, 4096, || Ok(()))
}

fn create(destination: &RecoveryDestination, payload: &[u8]) -> Result<(), Error> {
    destination.create(payload, 4096, || Ok(()))
}

#[test]
fn a_copy_round_trips_any_bytes_without_a_store() {
    let directory = tempfile::tempdir().unwrap();
    let destination = destination(directory.path());
    let binary: Vec<_> = (0..=255).collect();
    create(&destination, &binary).unwrap();
    assert_eq!(
        kind(create(&destination, b"")),
        ErrorKind::DestinationExists
    );
    let moved = directory.path().join("復旧 копия");
    fs::rename(destination.path(), &moved).unwrap();
    assert_eq!(RecoveryCopy::read(&moved, 256).unwrap().payload, binary);

    write(&destination, b"first").unwrap();
    write(&destination, b"").unwrap();
    let copy = RecoveryCopy::read(destination.path(), 1).unwrap();
    assert!(copy.payload.is_empty());
    assert_eq!(entries(directory.path()).len(), 2);

    let date = UNIX_EPOCH - Duration::from_millis(1250);
    let file = fs::OpenOptions::new().write(true).open(&moved).unwrap();
    file.set_modified(date).unwrap();
    assert_eq!(RecoveryCopy::read(&moved, 256).unwrap().modified_at, date);
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let mode = fs::metadata(moved).unwrap().permissions().mode();
        assert_eq!(mode & 0o777, 0o600);
    }
}

#[test]
fn damaged_copies_are_rejected() {
    let directory = tempfile::tempdir().unwrap();
    let destination = destination(directory.path());
    let path = destination.path();
    write(&destination, b"complete bytes").unwrap();
    let original = fs::read(path).unwrap();
    let mut damaged: Vec<_> = [0, 7, 19, 51, original.len() - 1]
        .map(|length| original[..length].to_vec())
        .into();
    for offset in [0, 12, 20, original.len() - 1] {
        let mut bytes = original.clone();
        bytes[offset] ^= 1;
        damaged.push(bytes);
    }
    damaged.push([&original[..], b"\0"].concat());
    for bytes in damaged {
        fs::write(path, &bytes).unwrap();
        assert_eq!(
            kind(RecoveryCopy::read(path, 4096)),
            ErrorKind::InvalidRecoveryCopy
        );
        assert_eq!(fs::read(path).unwrap(), bytes);
    }
    let mut newer = original;
    newer[8] = 2;
    fs::write(path, newer).unwrap();
    assert_eq!(
        kind(RecoveryCopy::read(path, 4096)),
        ErrorKind::UnsupportedVersion
    );
}

#[test]
fn limits_apply_to_reading_and_writing() {
    let directory = tempfile::tempdir().unwrap();
    let destination = destination(directory.path());
    write(&destination, b"old").unwrap();
    let before = fs::read(destination.path()).unwrap();
    for limit in [0, 3, MAX_PAYLOAD_BYTES + 1] {
        let result = destination.write::<Error>(b"longer", limit, || Ok(()));
        assert_eq!(kind(result), ErrorKind::InvalidInput);
    }
    assert_eq!(fs::read(destination.path()).unwrap(), before);
    assert_eq!(
        kind(RecoveryCopy::read(destination.path(), 2)),
        ErrorKind::InvalidRecoveryCopy
    );
    for (path, limit) in [
        (destination.path(), 0),
        (destination.path(), MAX_PAYLOAD_BYTES + 1),
        (Path::new("relative"), 1),
        (&directory.path().join("../copy"), 1),
        (&directory.path().join("copy\0suffix"), 1),
    ] {
        assert_eq!(
            kind(RecoveryCopy::read(path, limit)),
            ErrorKind::InvalidInput
        );
    }
    assert_eq!(
        kind(RecoveryCopy::read(&directory.path().join("absent"), 1)),
        ErrorKind::Io
    );
}

#[test]
fn a_check_sees_no_output_and_can_cancel_it() {
    let directory = tempfile::tempdir().unwrap();
    let destination = destination(directory.path());
    let cancel = || {
        assert!(!destination.path().exists());
        Err::<(), Box<dyn std::error::Error>>("cancelled".into())
    };
    for result in [
        destination.create(b"new", 4096, cancel),
        destination.write(b"new", 4096, cancel),
    ] {
        assert_eq!(result.unwrap_err().to_string(), "cancelled");
        assert!(entries(directory.path()).is_empty());
    }
    let result = destination.create::<Error>(b"new", 4096, || {
        fs::write(destination.path(), b"rival").unwrap();
        Ok(())
    });
    assert_eq!(kind(result), ErrorKind::DestinationExists);
    assert_eq!(fs::read(destination.path()).unwrap(), b"rival");
    assert_eq!(entries(directory.path()).len(), 1);
}

#[test]
fn output_inside_the_protected_directory_is_refused() {
    let directory = tempfile::tempdir().unwrap();
    let root = directory.path();
    let protected = root.join("Store");
    let refused = |output: &Path, names_alias| {
        let result = RecoveryDestination::resolve(&protected, output, names_alias);
        assert_eq!(kind(result), ErrorKind::InvalidDestination, "{output:?}");
    };
    // The name stays reserved even before the directory exists.
    refused(&protected, false);
    refused(&root.join("STORE"), true);
    refused(&root.join("missing/copy"), false);
    refused(Path::new("relative"), false);
    refused(&root.join("a\0b"), false);
    assert!(entries(root).is_empty());

    fs::create_dir_all(protected.join("BackupsV2")).unwrap();
    refused(&protected, false);
    refused(&protected.join("copy"), false);
    refused(&protected.join("BackupsV2/copy"), false);
    if root.join("store").is_dir() {
        refused(&root.join("store/copy"), false);
    }
    #[cfg(unix)]
    {
        std::os::unix::fs::symlink(&protected, root.join("alias")).unwrap();
        refused(&root.join("alias/copy"), false);
        for spelling in ["copy/", "copy/."] {
            refused(&root.join(spelling), false);
        }
    }
    fs::create_dir(root.join("Exports")).unwrap();
    RecoveryDestination::resolve(&protected, &root.join("Exports/STORE"), true).unwrap();
}

#[test]
fn swapped_directories_stop_the_export() {
    for replace in [false, true] {
        for swapped in ["store", "Exports"] {
            let directory = tempfile::tempdir().unwrap();
            let root = directory.path();
            let output = root.join("Exports/copy");
            for name in ["store", "Exports"] {
                fs::create_dir(root.join(name)).unwrap();
            }
            if replace {
                fs::write(&output, b"previous").unwrap();
            }
            let destination =
                RecoveryDestination::resolve(&root.join("store"), &output, false).unwrap();
            let swap = || {
                fs::rename(root.join(swapped), root.join("moved")).unwrap();
                fs::create_dir(root.join(swapped)).unwrap();
                Ok(())
            };
            let result = if replace {
                destination.write::<Error>(b"new", 4096, swap)
            } else {
                destination.create::<Error>(b"new", 4096, swap)
            };
            assert_eq!(kind(result), ErrorKind::DestinationChanged);
            let moved = if swapped == "Exports" {
                root.join("moved/copy")
            } else {
                output
            };
            assert_eq!(fs::read(moved).ok(), replace.then(|| b"previous".to_vec()));
            assert_eq!(
                kind(destination.write::<Error>(b"new", 4096, || panic!())),
                ErrorKind::DestinationChanged
            );
        }
    }
}

#[cfg(unix)]
#[test]
fn a_link_at_the_output_is_refused_and_a_parent_link_is_resolved() {
    use std::os::unix::{ffi::OsStrExt, fs::symlink};

    let directory = tempfile::tempdir().unwrap();
    let root = directory.path().canonicalize().unwrap();
    fs::create_dir(root.join("real")).unwrap();
    symlink(root.join("real"), root.join("alias")).unwrap();
    let store = root.join("store");
    let through = RecoveryDestination::resolve(&store, &root.join("alias/copy"), false).unwrap();
    assert_eq!(through.path(), root.join("real/copy"));
    write(&through, b"payload").unwrap();

    let link = root.join("link");
    symlink(through.path(), &link).unwrap();
    let before = fs::read(through.path()).unwrap();
    let linked = RecoveryDestination::resolve(&store, &link, false).unwrap();
    assert_eq!(kind(write(&linked, b"new")), ErrorKind::InvalidDestination);
    assert_eq!(kind(create(&linked, b"new")), ErrorKind::DestinationExists);
    assert_eq!(
        kind(RecoveryCopy::read(&link, 4096)),
        ErrorKind::InvalidRecoveryCopy
    );
    assert_eq!(fs::read(through.path()).unwrap(), before);

    let name = std::ffi::OsStr::from_bytes(b"copy\xff");
    RecoveryDestination::resolve(&store, &root.join(name), false).unwrap();
}
