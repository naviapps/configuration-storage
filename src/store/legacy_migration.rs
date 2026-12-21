use super::{BackupRevision, ConfigurationStore, OWNER_MARKER};
use crate::{
    ErrorCode, Failure,
    filesystem::{self, BackupSelection, Layout},
    legacy_sqlite, native_snapshot,
    snapshot::VerifiedSnapshot,
};
use sha2::{Digest, Sha256};
use std::{ffi::OsStr, io, path::Path};
use uuid::Uuid;

impl ConfigurationStore {
    /// Convert the selected legacy primary and checkpoint without changing their
    /// opaque bytes or editing generations. Original files and sidecars are kept.
    /// Close older writers before invoking this operation.
    ///
    /// Both selected records are verified before publication. The native primary
    /// commits first, retaining the legacy checkpoint if publication stops.
    /// Retrying can finish selecting the same verified checkpoint.
    /// An already native primary keeps its selection while its legacy checkpoint
    /// is converted independently.
    pub fn migrate_legacy(&self) -> Result<(), Failure> {
        let (_lease, layout) = self.lock()?;
        let native_selector = self.root().join(Layout::Native.active_backup());
        if layout == Layout::Native && filesystem::exists(&native_selector)? {
            let path = self.backup_path_at(self.root(), Layout::Native)?;
            self.require_clean_backup_path(&path)?;
            native_snapshot::read_generation(&path, &self.configuration)?;
            return Ok(());
        }

        let revision = BackupRevision {
            primary_layout: layout,
            backup_layout: Layout::Legacy,
            primary: filesystem::selection_fingerprint_at(self.root(), layout)?,
            backup: filesystem::backup_fingerprint_at(self.root(), None, Layout::Legacy)?,
        };
        let checkpoint = self
            .legacy_checkpoint_for_migration(&revision)?
            .map(|record| {
                let id =
                    Uuid::from_bytes(revision.backup.digest[..16].try_into().unwrap()).to_string();
                let filename = Layout::Native.snapshot_filename(&id);
                (record, id, filename)
            });
        if filesystem::has_backup_evidence(
            self.root(),
            Layout::Native,
            checkpoint
                .as_ref()
                .map(|(_, _, filename)| OsStr::new(filename)),
        )? {
            return Err(Failure::new(ErrorCode::InvalidStoredData));
        }

        let revision = if layout == Layout::Legacy {
            let Some(primary) = self.selected(Layout::Legacy)? else {
                return self.upgrade_empty_legacy(&revision);
            };
            let fingerprint = revision
                .primary
                .family_digest
                .ok_or_else(|| Failure::new(ErrorCode::Conflict))?;
            let primary = self.read_primary(&primary, Layout::Legacy, Some(fingerprint))?;
            self.upgrade_before_checkpoint(&primary, &revision)?
        } else {
            revision
        };

        if let Some((checkpoint, id, filename)) = checkpoint {
            self.publish_migrated_checkpoint(&checkpoint, &revision, &id, &filename)?;
        }
        Ok(())
    }

    fn legacy_checkpoint_for_migration(
        &self,
        revision: &BackupRevision,
    ) -> Result<Option<VerifiedSnapshot>, Failure> {
        let layout = Layout::Legacy;
        match &revision.backup.selection {
            BackupSelection::Checkpoint(name) => {
                let path = self.root().join(layout.backups()).join(name);
                let workspace = self.stage_backup_for_review(&path, revision)?;
                let copied = workspace.path().join(layout.backups()).join(name);
                legacy_sqlite::with_snapshot(
                    &copied,
                    &self.configuration,
                    legacy_sqlite::SnapshotRead::InspectionCopy,
                    |record| Ok(Some(record.into_owned())),
                )
            }
            BackupSelection::DamagedMarker(_) => Err(Failure::new(ErrorCode::InvalidStoredData)),
            BackupSelection::Unselected => {
                let path = self.backup_path_at(self.root(), layout)?;
                if filesystem::exists(&path)? || filesystem::has_sidecars(&path)? {
                    return Err(Failure::new(ErrorCode::InvalidStoredData));
                }
                Ok(None)
            }
        }
    }

    fn upgrade_empty_legacy(&self, revision: &BackupRevision) -> Result<(), Failure> {
        let marker = self.root().join(OWNER_MARKER);
        let staged =
            filesystem::staged_file(&marker, self.native_owner().as_bytes())?.into_temp_path();
        self.require_backup_revision(revision, None)?;
        if self.selected(Layout::Legacy)?.is_some() || self.selected(Layout::Native)?.is_some() {
            return Err(Failure::new(ErrorCode::Conflict));
        }
        filesystem::atomic_replace(&staged, &marker)
    }

    fn publish_migrated_checkpoint(
        &self,
        snapshot: &VerifiedSnapshot,
        revision: &BackupRevision,
        id: &str,
        filename: &str,
    ) -> Result<(), Failure> {
        let layout = Layout::Native;
        let directory = self.root().join(layout.backups());
        let candidate = directory.join(filename);
        let selector = self.root().join(layout.active_backup());
        let reservation = Some(OsStr::new(filename));
        self.require_backup_revision(revision, reservation)?;
        filesystem::directory(&directory)?;
        let mut digest = Sha256::new();
        let file = native_snapshot::stage_checkpoint(
            self.root(),
            &self.configuration,
            snapshot,
            Some(&mut digest),
        )?;
        let expected = digest.finalize().into();
        filesystem::require_staged_file(&file, ErrorCode::BackupChanged)?;
        // The candidate name binds the exact legacy selector and file family.
        // An interrupted migration may reuse its byte-identical private stage.
        if !filesystem::exists(&candidate)? {
            persist_checkpoint_file(file, &candidate)?;
        }
        filesystem::sync_directory(&directory)?;
        #[cfg(test)]
        super::tests::phase(super::tests::Phase::FreshBackupStaged);
        let staged = filesystem::staged_file(&selector, id.as_bytes())?.into_temp_path();
        self.require_backup_revision(revision, reservation)?;
        if !Self::fresh_snapshot_matches(&candidate, expected)? {
            return Err(Failure::new(ErrorCode::BackupChanged));
        }
        persist_checkpoint_file(staged, &selector)?;
        filesystem::sync_directory(self.root())
    }
}

fn persist_checkpoint_file(source: tempfile::TempPath, destination: &Path) -> Result<(), Failure> {
    filesystem::persist_new(source, destination).map_err(|error| {
        if error.kind() == io::ErrorKind::AlreadyExists {
            Failure::new(ErrorCode::BackupChanged)
        } else {
            error.into()
        }
    })
}
