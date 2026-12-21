use configuration_storage::{
    Configuration, ConfigurationStore, SnapshotCandidateSource, read_recovery_copy,
};
use std::{path::Path, process::Command};

pub(crate) fn verify_export(
    fixture: &Path,
    executable: &Path,
) -> Result<(), Box<dyn std::error::Error>> {
    let configuration = Configuration {
        directory: fixture.join("store"),
        owner: "com.example.storage.migration-install".into(),
        maximum_payload_bytes: 4096,
    };
    let store = ConfigurationStore::open(configuration.clone())?;
    let payload = [0, 0xff, 0x80, 0];
    let saved = store.save(None, &payload)?;
    let generation = saved.generation.as_str();
    let preparation = store.prepare_backup(generation)?;
    store.create_backup(generation, &preparation.token)?;
    store.save(Some(generation), b"active configuration")?;
    let checkpoints =
        store.list_snapshot_candidates(16, None, Some(SnapshotCandidateSource::Backup))?;
    let [checkpoint] = checkpoints.candidates.as_slice() else {
        return Err("Expected one checkpoint to export".into());
    };
    drop(store);

    let destination = fixture.join("checkpoint.recovery");
    let status = Command::new(executable)
        .arg("export")
        .arg(&configuration.directory)
        .arg(&configuration.owner)
        .arg(configuration.maximum_payload_bytes.to_string())
        .arg(&checkpoint.id)
        .arg(&destination)
        .status()?;
    if !status.success() {
        return Err(format!("Migration command failed ({status})").into());
    }
    let exported = read_recovery_copy(&destination, configuration.maximum_payload_bytes)?;
    if exported.payload != payload {
        return Err("Migration command exported different checkpoint bytes".into());
    }
    Ok(())
}
