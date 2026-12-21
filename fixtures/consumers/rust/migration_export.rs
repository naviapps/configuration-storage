use configuration_storage::{Configuration, ConfigurationStore, read_recovery_copy};
use std::{
    fs,
    path::Path,
    process::{Command, Stdio},
};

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
    let checkpoint_payload = [0, 0xff, 0x80, 0];
    let primary_payload = b"active configuration";
    let saved = store.save(None, &checkpoint_payload)?;
    let generation = saved.generation.as_str();
    let preparation = store.prepare_backup(generation)?;
    store.create_backup(generation, &preparation.token)?;
    store.save(Some(generation), primary_payload)?;
    drop(store);

    let command = |action: &str| {
        let mut command = Command::new(executable);
        command
            .arg(action)
            .arg(&configuration.directory)
            .arg(&configuration.owner)
            .arg(configuration.maximum_payload_bytes.to_string());
        command
    };
    let listing = command("list").stderr(Stdio::inherit()).output()?;
    if !listing.status.success() {
        return Err(format!(
            "Migration command could not list candidates ({})",
            listing.status
        )
        .into());
    }
    let mut primary = None;
    let mut checkpoint = None;
    for line in std::str::from_utf8(&listing.stdout)?.lines() {
        match line.split('\t').collect::<Vec<_>>().as_slice() {
            ["candidate", id, "generation", "true"] if primary.is_none() => primary = Some(*id),
            ["candidate", id, "backup", "true"] if checkpoint.is_none() => checkpoint = Some(*id),
            _ => return Err(format!("Unexpected migration candidate row {line:?}").into()),
        }
    }
    let primary = primary.ok_or("Expected one selected primary")?;
    let checkpoint = checkpoint.ok_or("Expected one selected checkpoint")?;

    for (id, expected, name) in [
        (primary, primary_payload.as_slice(), "primary.recovery"),
        (
            checkpoint,
            checkpoint_payload.as_slice(),
            "checkpoint.recovery",
        ),
    ] {
        let destination = fixture.join(name);
        let status = command("export").arg(id).arg(&destination).status()?;
        if !status.success() {
            return Err(format!("Migration command could not export {name} ({status})").into());
        }
        let exported = read_recovery_copy(&destination, configuration.maximum_payload_bytes)?;
        if exported.payload != expected {
            return Err(format!("Migration command exported different bytes to {name}").into());
        }
    }

    let destination = fixture.join("checkpoint.recovery");
    let existing = b"previous contents";
    fs::write(&destination, existing)?;
    let duplicate = command("export")
        .arg(checkpoint)
        .arg(&destination)
        .output()?;
    if duplicate.status.success() || fs::read(&destination)? != existing {
        return Err("Migration command did not preserve the existing destination".into());
    }
    Ok(())
}
