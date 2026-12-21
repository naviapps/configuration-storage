use configuration_storage::{
    Configuration, ConfigurationStore, ErrorCode, Snapshot, SnapshotCandidateSource,
    read_recovery_copy,
};
use std::{path::PathBuf, process::Command};

fn main() {
    let mut arguments = std::env::args_os().skip(1);
    let owned = PathBuf::from(arguments.next().expect("owned fixture directory"));
    assert!(owned.is_absolute());
    let configuration = Configuration {
        directory: owned.join("store"),
        owner: "com.example.standalone.storage".into(),
        maximum_payload_bytes: 4096,
    };
    let store = ConfigurationStore::open(configuration.clone()).unwrap();
    let payload = [0, 0xff, 0x80, 0];
    let saved = store.save(None, &payload).unwrap();
    let generation = saved.generation.as_str();

    let preparation = store.prepare_backup(generation).unwrap();
    store.create_backup(generation, &preparation.token).unwrap();
    assert_eq!(store.load_if_changed(generation).unwrap(), None);
    let edited = ConfigurationStore::open_existing(configuration.clone())
        .unwrap()
        .save(Some(generation), b"later edit")
        .unwrap();
    assert_eq!(edited.payload, b"later edit");
    assert_eq!(
        store.load_if_changed(generation).unwrap(),
        Some(Snapshot::Initialized(edited.clone()))
    );
    let stale_write = store.save(Some(generation), b"stale edit").unwrap_err();
    assert_eq!(stale_write.code, ErrorCode::Conflict);
    assert_eq!(store.load().unwrap(), Snapshot::Initialized(edited));

    let checkpoints = store
        .list_snapshot_candidates(16, None, Some(SnapshotCandidateSource::Backup))
        .unwrap();
    let [checkpoint] = checkpoints.candidates.as_slice() else {
        panic!("expected the current checkpoint reference");
    };
    let review = store.review_snapshot_candidate(&checkpoint.id).unwrap();
    assert_eq!(review.payload, payload);
    let restored = store
        .restore_snapshot(&review.payload, &review.token)
        .unwrap();
    drop(store);

    let reopened = ConfigurationStore::open_existing(configuration).unwrap();
    assert_eq!(restored.payload, payload);
    assert_eq!(reopened.load().unwrap(), Snapshot::Initialized(restored));
    println!("Standalone ConfigurationStorage client restored and reopened an opaque checkpoint.");

    if let Some(executable) = arguments.next().map(PathBuf::from) {
        assert!(executable.is_absolute());
        let configuration = reopened.configuration();
        let destination = owned.join("checkpoint.recovery");
        let status = Command::new(executable)
            .arg("export")
            .arg(&configuration.directory)
            .arg(&configuration.owner)
            .arg(configuration.maximum_payload_bytes.to_string())
            .arg(&checkpoint.id)
            .arg(&destination)
            .status()
            .unwrap();
        assert!(
            status.success(),
            "Installed migration command failed: {status}"
        );
        let exported =
            read_recovery_copy(&destination, configuration.maximum_payload_bytes).unwrap();
        assert_eq!(exported.payload, payload);
        println!("Installed configuration-storage-migrate exported the opaque checkpoint.");
    }
}
