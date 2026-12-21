#[path = "../../../tests/fixtures/legacy.rs"]
mod legacy;

use configuration_storage::read_recovery_copy;
use std::{
    fs,
    path::Path,
    process::{Command, Stdio},
};
use uuid::Uuid;

pub(crate) fn verify_migration(
    fixture: &Path,
    executable: &Path,
) -> Result<(), Box<dyn std::error::Error>> {
    let store = fixture.join("store");
    let owner = "com.example.storage.migration-install";
    let maximum_payload_bytes = 4096;
    let legacy_id = Uuid::new_v4().to_string();
    let checkpoint_payload = [0, 0xff, 0x80, 0];
    let primary_payload = b"active configuration";
    fs::create_dir(&store)?;
    fs::write(store.join("store-owner"), owner)?;
    fs::write(store.join("store.lock"), [])?;
    let selector = store.join("active-generation");
    fs::write(&selector, &legacy_id)?;
    let generations = store.join("Generations");
    let backups = store.join("Backups");
    fs::create_dir(&generations)?;
    fs::create_dir(&backups)?;
    let legacy_primary = generations.join(format!("{legacy_id}.sqlite"));
    let legacy_checkpoint = backups.join("snapshot.sqlite");
    drop(legacy::create(
        &legacy_primary,
        owner,
        &legacy_id,
        primary_payload,
    ));
    drop(legacy::create(
        &legacy_checkpoint,
        owner,
        &Uuid::new_v4().to_string(),
        &checkpoint_payload,
    ));
    let originals = [
        (&selector, legacy_id.into_bytes()),
        (&legacy_primary, fs::read(&legacy_primary)?),
        (&legacy_checkpoint, fs::read(&legacy_checkpoint)?),
    ];

    let command = |action: &str| {
        let mut command = Command::new(executable);
        command
            .arg(action)
            .arg(&store)
            .arg(owner)
            .arg(maximum_payload_bytes.to_string());
        command
    };

    let [old_primary, old_checkpoint] = selected_candidates(command("list"))?;
    let upgraded = command("upgrade").status()?;
    if !upgraded.success() {
        return Err(
            format!("Migration command could not upgrade the legacy store ({upgraded})").into(),
        );
    }
    let [primary, checkpoint] = selected_candidates(command("list"))?;
    if primary == old_primary || checkpoint == old_checkpoint {
        return Err("Migration did not select new primary and checkpoint candidates".into());
    }
    for (path, contents) in originals {
        if fs::read(path)? != contents {
            return Err(format!("Migration changed {}", path.display()).into());
        }
    }

    for (id, expected, name) in [
        (&primary, primary_payload.as_slice(), "primary.recovery"),
        (
            &checkpoint,
            checkpoint_payload.as_slice(),
            "checkpoint.recovery",
        ),
    ] {
        let destination = fixture.join(name);
        let status = command("export").arg(id).arg(&destination).status()?;
        if !status.success() {
            return Err(format!("Migration command could not export {name} ({status})").into());
        }
        let exported = read_recovery_copy(&destination, maximum_payload_bytes)?;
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

fn selected_candidates(mut command: Command) -> Result<[String; 2], Box<dyn std::error::Error>> {
    let listing = command.stderr(Stdio::inherit()).output()?;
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
            ["candidate", _, "generation" | "backup", "false"] => (),
            _ => return Err(format!("Unexpected migration candidate row {line:?}").into()),
        }
    }
    Ok([
        primary.ok_or("Expected one selected primary")?.into(),
        checkpoint.ok_or("Expected one selected checkpoint")?.into(),
    ])
}
