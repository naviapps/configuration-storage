#![cfg(feature = "legacy-sqlite")]

#[path = "../fixtures/consumers/rust/migration_export.rs"]
mod migration_export;

use std::path::Path;

#[test]
fn upgrades_and_exports_selected_snapshots() -> Result<(), Box<dyn std::error::Error>> {
    let fixture = tempfile::tempdir()?;
    let executable = Path::new(env!("CARGO_BIN_EXE_configuration-storage-migrate"));
    migration_export::verify_migration(fixture.path(), executable)
}
