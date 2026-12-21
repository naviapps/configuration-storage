use configuration_storage::{
    Configuration, ConfigurationStore, ErrorCode, Snapshot, SnapshotCandidateSource,
};
use std::path::PathBuf;

fn main() {
    let owned = PathBuf::from(std::env::args_os().nth(1).expect("owned fixture directory"));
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
}
