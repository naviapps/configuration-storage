use configuration_storage::{
    Configuration, ConfigurationStore, SnapshotCandidateSource, read_recovery_copy,
};
use std::{
    env::{self, consts::EXE_SUFFIX},
    fs,
    path::{Path, PathBuf},
    process::{Command, Stdio},
};

const REPOSITORY: &str = "https://github.com/naviapps/configuration-storage.git";
const MIGRATION_COMMAND: &str = "configuration-storage-migrate";

fn main() -> Result<(), Box<dyn std::error::Error>> {
    let mut arguments = env::args_os().skip(1);
    let scratch = PathBuf::from(
        arguments
            .next()
            .ok_or("Expected a distribution directory")?,
    );
    let target = arguments.next().ok_or("Expected a Rust target")?;
    if !scratch.is_absolute() {
        return Err("Expected an absolute distribution directory".into());
    }

    let head = Command::new("git")
        .args(["rev-parse", "--verify", "HEAD^{commit}"])
        .stderr(Stdio::inherit())
        .output()?;
    if !head.status.success() {
        return Err(format!("Could not resolve the checkout commit ({})", head.status).into());
    }
    let revision = std::str::from_utf8(&head.stdout)?.trim();

    let cargo_home = scratch.join("cargo-home");
    let fixture = scratch.join("fixture");
    let install = scratch.join("install");
    let build = scratch.join("target");
    fs::create_dir(&cargo_home)?;
    fs::create_dir(&fixture)?;

    let status = Command::new("cargo")
        .env("CARGO_HOME", &cargo_home)
        .args([
            "install", "--locked", "--git", REPOSITORY, "--rev", revision,
        ])
        .args(["--features", "legacy-sqlite", "--bin", MIGRATION_COMMAND])
        .arg("--target")
        .arg(&target)
        .arg("--root")
        .arg(&install)
        .arg("--target-dir")
        .arg(&build)
        .status()?;
    if !status.success() {
        return Err(format!("Could not install the migration command ({status})").into());
    }

    let executable = install
        .join("bin")
        .join(format!("{MIGRATION_COMMAND}{EXE_SUFFIX}"));
    verify_export(&fixture, &executable)
}

fn verify_export(fixture: &Path, executable: &Path) -> Result<(), Box<dyn std::error::Error>> {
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
        return Err(format!("Installed migration command failed ({status})").into());
    }
    let exported = read_recovery_copy(&destination, configuration.maximum_payload_bytes)?;
    if exported.payload != payload {
        return Err("Installed migration command exported different checkpoint bytes".into());
    }
    println!("Installed configuration-storage-migrate exported the opaque checkpoint.");
    Ok(())
}
