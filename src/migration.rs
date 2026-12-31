use crate::{
    ErrorKind, Result, Store,
    backup::BackupRevision,
    files::{self, BackupSelection, Layout},
    format, legacy,
    publish::{is_intact, persist_new_or},
    snapshot::Record,
    store::OWNER_MARKER,
};
use sha2::{Digest, Sha256};
use std::ffi::OsStr;
use uuid::Uuid;

struct LegacyBackup {
    record: Record,
    id: String,
    filename: String,
}

impl Store {
    /// Convert a SQLite store and its backup to the current format.
    ///
    /// Payloads and generations stay the same, and the SQLite files are kept. Close every program
    /// that uses the old format first. If this is interrupted, call it again. It does nothing to
    /// a store that is already converted.
    pub fn migrate_legacy(&self) -> Result<()> {
        let (_lock, layout) = self.lock()?;
        let native_selector = self.root().join(Layout::Native.active_backup());
        if layout == Layout::Native && files::exists(&native_selector)? {
            let path = self.backup_path(self.root(), Layout::Native)?;
            self.require_clean_backup(&path)?;
            format::read_generation(&path, &self.options)?;
            return Ok(());
        }
        let revision = BackupRevision {
            primary_layout: layout,
            backup_layout: Layout::Legacy,
            primary: files::selection_fingerprint_at(self.root(), layout)?,
            backup: files::backup_fingerprint_at(self.root(), None, Layout::Legacy)?,
        };
        // Verify both records before publishing either.
        let backup = self.read_legacy_backup(&revision)?;
        let reserved = backup.as_ref().map(|backup| OsStr::new(&backup.filename));
        if files::has_backup_evidence(self.root(), Layout::Native, reserved)? {
            return Err(ErrorKind::Damaged.into());
        }
        let revision = if layout == Layout::Legacy {
            let Some(path) = self.selected(Layout::Legacy)? else {
                return self.migrate_empty(&revision);
            };
            let family = revision.primary.family_digest.ok_or(ErrorKind::Conflict)?;
            let (primary, _) = legacy::read_captured(&path, &self.options, Some(family))
                .map_err(|error| self.preserve_error(error, &path))?;
            self.upgrade_primary(&primary, &revision)?
        } else {
            revision
        };
        match backup {
            Some(backup) => self.publish_migrated_backup(&backup, &revision),
            None => Ok(()),
        }
    }

    fn read_legacy_backup(&self, revision: &BackupRevision) -> Result<Option<LegacyBackup>> {
        let layout = Layout::Legacy;
        let name = match &revision.backup.selection {
            BackupSelection::Checkpoint(name) => name,
            BackupSelection::DamagedMarker(_) => return Err(ErrorKind::Damaged.into()),
            BackupSelection::Unselected => {
                let path = self.backup_path(self.root(), layout)?;
                if files::exists(&path)? || files::has_sidecars(&path)? {
                    return Err(ErrorKind::Damaged.into());
                }
                return Ok(None);
            }
        };
        let path = self.root().join(layout.backups()).join(name);
        let workspace = self.copy_backup(&path, revision)?;
        let copy = workspace.path().join(layout.backups()).join(name);
        let record = legacy::read_copy(&copy, &self.options, legacy::Access::Recover)?;
        // Derive the name from the legacy files, so that a retry finds its earlier attempt.
        let id = Uuid::from_bytes(revision.backup.digest[..16].try_into().unwrap()).to_string();
        Ok(Some(LegacyBackup {
            record,
            filename: Layout::Native.snapshot_filename(&id),
            id,
        }))
    }

    fn migrate_empty(&self, revision: &BackupRevision) -> Result<()> {
        let marker = self.root().join(OWNER_MARKER);
        let staged = files::staged_file(&marker, self.native_owner().as_bytes())?.into_temp_path();
        self.require_backup_revision(revision, None)?;
        if self.selected(Layout::Legacy)?.is_some() || self.selected(Layout::Native)?.is_some() {
            return Err(ErrorKind::Conflict.into());
        }
        files::atomic_replace(&staged, &marker)
    }

    fn publish_migrated_backup(
        &self,
        backup: &LegacyBackup,
        revision: &BackupRevision,
    ) -> Result<()> {
        let layout = Layout::Native;
        let changed = ErrorKind::Changed;
        let directory = self.root().join(layout.backups());
        let candidate = directory.join(&backup.filename);
        let selector = self.root().join(layout.active_backup());
        let reserved = Some(OsStr::new(&backup.filename));
        self.require_backup_revision(revision, reserved)?;
        files::directory(&directory)?;
        let mut digest = Sha256::new();
        let staged = format::stage_copy(
            self.root(),
            &self.options,
            &backup.record,
            Some(&mut digest),
        )?;
        files::require_staged_file(&staged, changed)?;
        if !files::exists(&candidate)? {
            persist_new_or(staged, &candidate, changed)?;
        }
        files::sync_directory(&directory)?;
        #[cfg(test)]
        crate::tests::phase(crate::tests::Phase::FreshBackupStaged);
        let staged = files::staged_file(&selector, backup.id.as_bytes())?.into_temp_path();
        self.require_backup_revision(revision, reserved)?;
        if !is_intact(&candidate, digest.finalize().into())? {
            return Err(changed.into());
        }
        persist_new_or(staged, &selector, changed)?;
        files::sync_directory(self.root())
    }
}
