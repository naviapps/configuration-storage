#[cfg(feature = "legacy-sqlite")]
use crate::legacy;
use crate::{
    Error, ErrorKind, Generation, Result, Snapshot, Store,
    files::{self, BackupSelection, Layout},
    format,
    publish::{Publication, Source, Staged, publish_snapshot},
    snapshot::Record,
};
use sha2::{Digest, Sha256};
use std::{
    ffi::OsStr,
    fs,
    io::Write,
    path::{Path, PathBuf},
    time::SystemTime,
};

/// What to do with the existing backup when making a new one.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum BackupAction {
    /// Overwrite it.
    Replace,
    /// Keep its file and write the new backup next to it. The old one stays available through
    /// [`Store::snapshots`].
    Retain,
}

/// The exact files behind the current payload and its backup.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct BackupRevision {
    pub(crate) primary_layout: Layout,
    pub(crate) backup_layout: Layout,
    pub(crate) primary: files::SelectionFingerprint,
    pub(crate) backup: files::BackupFingerprint,
}

struct CapturedBackup {
    path: PathBuf,
    snapshot: Option<(Snapshot, SystemTime)>,
}

impl Store {
    /// Make the current payload the backup.
    ///
    /// `expected` is the generation the caller has already accepted as valid. `review` sees the
    /// existing backup and decides what happens to it. An error cancels the backup. `review` is
    /// skipped if there is no backup, and for a backup this `Store` made or already let `review`
    /// replace. A damaged backup is kept as with [`BackupAction::Retain`].
    ///
    /// Fails with [`ErrorKind::Conflict`] if the store moved past `expected`, and with
    /// [`ErrorKind::Changed`] if the files changed during `review`.
    pub fn back_up<E: From<Error>>(
        &self,
        expected: &Generation,
        review: impl FnOnce(&Snapshot) -> Result<BackupAction, E>,
    ) -> Result<(), E> {
        let (captured, revision) = self.capture_for_backup(expected)?;
        match captured {
            Ok(CapturedBackup { path, snapshot }) => {
                let action = match &snapshot {
                    Some((snapshot, _)) if !self.is_accepted_backup(&snapshot.generation) => {
                        let action = review(snapshot)?;
                        if action == BackupAction::Replace {
                            self.accept_backup(&snapshot.generation);
                        }
                        action
                    }
                    _ => BackupAction::Replace,
                };
                if action == BackupAction::Replace {
                    let _lock = self.lock()?;
                    self.require_backup_revision(&revision, None)?;
                    let reviewed = snapshot.map(|(snapshot, _)| (path, snapshot));
                    self.replace_backup(expected, &revision, reviewed)?;
                    self.accept_backup(expected);
                    return Ok(());
                }
            }
            Err(error) if error.kind() == ErrorKind::Damaged => {}
            Err(error) => return Err(error.into()),
        }
        self.write_fresh_backup(expected, Some(&revision))
            .map_err(E::from)
    }

    /// Make the current payload the backup and keep the files of the previous one.
    ///
    /// Use this to repair a damaged backup. It also converts a legacy store, but refuses to
    /// supersede a backup that belongs to another owner or a newer format.
    pub fn rebuild_backup(&self, expected: &Generation) -> Result<()> {
        self.write_fresh_backup(expected, None)
    }

    fn capture_for_backup(
        &self,
        expected: &Generation,
    ) -> Result<(Result<CapturedBackup>, BackupRevision)> {
        let (_lock, _) = self.lock()?;
        let revision = self.backup_revision()?;
        if revision.primary_layout != Layout::Native || revision.backup_layout != Layout::Native {
            return Err(ErrorKind::LegacyFormat.into());
        }
        self.require_primary_generation(expected, Layout::Native)?;
        let captured = self.capture_backup(&revision);
        if captured.is_ok() {
            self.require_backup_revision(&revision, None)?;
        }
        Ok((captured, revision))
    }

    fn capture_backup(&self, revision: &BackupRevision) -> Result<CapturedBackup> {
        let path = self.backup_path(self.root(), revision.backup_layout)?;
        self.require_clean_backup(&path)?;
        #[cfg(test)]
        crate::tests::phase(crate::tests::Phase::CapturePathResolved);
        let workspace = self.copy_backup(&path, revision)?;
        // Matching bytes can still hold an invalid selector or an unselected file. Resolve the
        // private copy with the live rules before trusting its contents.
        let copy = self.backup_path(workspace.path(), revision.backup_layout)?;
        self.require_clean_backup(&copy)?;
        let path = self
            .root()
            .join(revision.backup_layout.backups())
            .join(copy.file_name().unwrap());
        if !files::exists(&copy)? {
            return Ok(CapturedBackup {
                path,
                snapshot: None,
            });
        }
        let record = match revision.backup_layout {
            #[cfg(feature = "legacy-sqlite")]
            Layout::Legacy => {
                legacy::read_copy(&copy, &self.options, legacy::Access::VerifiedReadOnly)
            }
            #[cfg(not(feature = "legacy-sqlite"))]
            Layout::Legacy => Err(ErrorKind::LegacyFormat.into()),
            Layout::Native => format::read(&copy, &self.options),
        }
        .map_err(|error| self.preserve_error(error, &path))?;
        let modified_at = fs::metadata(&path)?.modified()?;
        Ok(CapturedBackup {
            path,
            snapshot: Some((record.into_snapshot(), modified_at)),
        })
    }

    /// Copy the backup privately and require the copy to match `revision`. Comparing the live
    /// files before and after could accept A, then B while copying, then A again.
    pub(crate) fn copy_backup(
        &self,
        path: &Path,
        revision: &BackupRevision,
    ) -> Result<tempfile::TempDir> {
        let workspace = tempfile::Builder::new()
            .prefix("configuration-backup-review-")
            .tempdir()?;
        let layout = revision.backup_layout;
        let directory = workspace.path().join(layout.backups());
        fs::create_dir(&directory)?;
        let marker = self.root().join(layout.active_backup());
        if files::exists(&marker)? {
            files::private_new_file(&workspace.path().join(layout.active_backup()))?
                .write_all(&files::small_file(&marker)?)?;
        }
        files::copy_family_into(path, &directory, false)?;
        if files::backup_fingerprint_at(workspace.path(), None, layout)? != revision.backup {
            return Err(ErrorKind::Changed.into());
        }
        Ok(workspace)
    }

    /// Read the selected backup together with the revision that `Review` binds to.
    pub(crate) fn read_backup(&self) -> Result<(Snapshot, SystemTime, BackupRevision)> {
        let revision = self.backup_revision()?;
        let path = self.backup_path(self.root(), revision.backup_layout)?;
        self.require_clean_backup(&path)?;
        if !files::exists(&path)? {
            return Err(ErrorKind::BackupNotFound.into());
        }
        let (snapshot, modified_at) = self
            .capture_backup(&revision)?
            .snapshot
            .ok_or(ErrorKind::Changed)?;
        #[cfg(test)]
        crate::tests::phase(crate::tests::Phase::ReadBackupCaptured);
        self.require_backup_revision(&revision, None)?;
        Ok((snapshot, modified_at, revision))
    }

    fn replace_backup(
        &self,
        expected: &Generation,
        revision: &BackupRevision,
        reviewed: Option<(PathBuf, Snapshot)>,
    ) -> Result<()> {
        #[cfg(test)]
        crate::tests::phase(crate::tests::Phase::RotationAdmitted);
        let current = self.read_expected_primary(expected, revision.primary_layout)?;
        let reviewed = match reviewed {
            Some((path, snapshot)) => {
                let selected = self.backup_path(self.root(), revision.backup_layout)?;
                self.require_clean_backup(&selected)?;
                if selected != path {
                    return Err(ErrorKind::Changed.into());
                }
                Some((path, snapshot))
            }
            None => {
                let captured = self.capture_backup(revision)?;
                captured
                    .snapshot
                    .map(|(snapshot, _)| (captured.path, snapshot))
            }
        };
        #[cfg(test)]
        crate::tests::phase(crate::tests::Phase::RotationCaptured);
        match reviewed {
            Some((_, snapshot)) if current.matches(&snapshot) => {
                #[cfg(test)]
                crate::tests::phase(crate::tests::Phase::BeforeRotationPublication);
                self.require_backup_revision(revision, None)
            }
            Some((path, _)) => self.publish_backup(&current, Some(&path), revision),
            None => self.publish_backup(&current, None, revision),
        }
    }

    fn write_fresh_backup(
        &self,
        expected: &Generation,
        reviewed: Option<&BackupRevision>,
    ) -> Result<()> {
        let (_lock, _) = self.lock()?;
        let revision = self.backup_revision()?;
        if reviewed.is_some_and(|reviewed| *reviewed != revision) {
            return Err(ErrorKind::Changed.into());
        }
        #[cfg(test)]
        crate::tests::phase(crate::tests::Phase::ReconstructionAdmitted);
        let current = self.read_expected_primary(expected, revision.primary_layout)?;
        self.require_supersedable_backup(&revision)?;
        if let BackupSelection::DamagedMarker(digest) = &revision.backup.selection {
            let name = revision.backup_layout.active_backup();
            self.preserve_selector(name, *digest)?;
        }
        let revision = if revision.primary_layout == Layout::Legacy {
            self.upgrade_primary(&current, &revision)?
        } else {
            revision
        };
        self.publish_backup(&current, None, &revision)?;
        self.accept_backup(expected);
        Ok(())
    }

    /// Damaged backups can be superseded. Readable ones from another owner or version cannot.
    fn require_supersedable_backup(&self, revision: &BackupRevision) -> Result<()> {
        let BackupSelection::Checkpoint(name) = &revision.backup.selection else {
            return Ok(());
        };
        let layout = revision.backup_layout;
        let path = self.root().join(layout.backups()).join(name);
        let workspace = self.copy_backup(&path, revision)?;
        let copy = workspace.path().join(layout.backups()).join(name);
        let read = match layout {
            #[cfg(feature = "legacy-sqlite")]
            Layout::Legacy => {
                legacy::read_copy(&copy, &self.options, legacy::Access::Recover).map(drop)
            }
            #[cfg(not(feature = "legacy-sqlite"))]
            Layout::Legacy => Err(ErrorKind::LegacyFormat.into()),
            Layout::Native => format::read_generation(&copy, &self.options).map(drop),
        };
        match read {
            Err(error) if error.kind() == ErrorKind::Damaged => Ok(()),
            read => read,
        }
    }

    fn publish_backup(
        &self,
        current: &Record,
        replace: Option<&Path>,
        revision: &BackupRevision,
    ) -> Result<()> {
        let layout = Layout::Native;
        let directory = self.root().join(layout.backups());
        files::directory(&directory)?;
        let mut digest = Sha256::new();
        let path = format::stage_copy(self.root(), &self.options, current, Some(&mut digest))?;
        if let Some(destination) = replace {
            #[cfg(test)]
            crate::tests::phase(crate::tests::Phase::BeforeRotationPublication);
            self.require_backup_revision(revision, None)?;
            files::atomic_replace(&path, destination)?;
            return self.confirm_backup(current);
        }
        publish_snapshot(
            Staged {
                path,
                digest: digest.finalize().into(),
            },
            &directory,
            &self.root().join(layout.active_backup()),
            ErrorKind::Changed,
            |reserved| {
                #[cfg(test)]
                {
                    crate::tests::phase(crate::tests::Phase::FreshBackupStaged);
                    crate::tests::phase(crate::tests::Phase::BeforeRotationPublication);
                }
                self.require_backup_revision(revision, Some(reserved))?;
                Ok(Publication::Replace)
            },
            |_, _| self.confirm_backup(current),
        )
    }

    fn confirm_backup(&self, current: &Record) -> Result<()> {
        #[cfg(test)]
        crate::tests::phase(crate::tests::Phase::BackupPublished);
        let (snapshot, _, _) = self.read_backup()?;
        if !current.matches(&snapshot) {
            return Err(ErrorKind::Conflict.into());
        }
        Ok(())
    }

    /// Convert the primary to the native layout and leave the legacy backup selected.
    pub(crate) fn upgrade_primary(
        &self,
        current: &Record,
        revision: &BackupRevision,
    ) -> Result<BackupRevision> {
        let changed = ErrorKind::Changed;
        let validate = || {
            self.require_backup_revision(revision, None)?;
            if files::has_backup_evidence(self.root(), Layout::Native, None)? {
                return Err(changed.into());
            }
            Ok(())
        };
        validate()?;
        let backup_layout = files::backup_layout(self.root(), None, Layout::Native)?;
        let backup = files::backup_fingerprint_at(self.root(), None, backup_layout)?;
        self.publish_generation(
            Layout::Legacy,
            Source::Preserve(current),
            Publication::Create,
            changed,
            |_| validate(),
        )?;
        let migrated = self.backup_revision()?;
        if migrated.backup_layout != backup_layout || migrated.backup != backup {
            return Err(changed.into());
        }
        self.require_primary_generation(&current.generation, Layout::Native)?;
        Ok(migrated)
    }

    fn require_primary_generation(&self, expected: &Generation, layout: Layout) -> Result<()> {
        let path = self.selected_primary(layout)?;
        let generation = format::read_generation(&path, &self.options)
            .map_err(|error| self.preserve_error(error, &path))?;
        if generation != *expected {
            return Err(ErrorKind::Conflict.into());
        }
        Ok(())
    }

    fn read_expected_primary(&self, expected: &Generation, layout: Layout) -> Result<Record> {
        let current = self.read_primary(&self.selected_primary(layout)?, layout)?;
        if current.generation != *expected {
            return Err(ErrorKind::Conflict.into());
        }
        Ok(current)
    }

    fn backup_revision(&self) -> Result<BackupRevision> {
        self.backup_revision_excluding(None)
    }

    fn backup_revision_excluding(&self, reserved: Option<&OsStr>) -> Result<BackupRevision> {
        let primary_layout = self.layout()?;
        let backup_layout =
            files::backup_layout(self.root(), reserved, primary_layout)?.require_decoder()?;
        Ok(BackupRevision {
            primary_layout,
            backup_layout,
            primary: files::selection_fingerprint_at(self.root(), primary_layout)?,
            backup: files::backup_fingerprint_at(self.root(), reserved, backup_layout)?,
        })
    }

    pub(crate) fn require_backup_revision(
        &self,
        revision: &BackupRevision,
        reserved: Option<&OsStr>,
    ) -> Result<()> {
        if self.backup_revision_excluding(reserved)? != *revision {
            return Err(ErrorKind::Changed.into());
        }
        Ok(())
    }

    /// Resolve the backup inside `root`, which is the store or a private copy of it.
    pub(crate) fn backup_path(&self, root: &Path, layout: Layout) -> Result<PathBuf> {
        let directory = root.join(layout.backups());
        let has_directory = files::exists(&directory)?;
        if has_directory {
            files::existing_directory(&directory)?;
        }
        let marker = root.join(layout.active_backup());
        let damaged_marker = |error: Error| {
            // Never report a recovery location for a temporary copy.
            let preserved = (root == self.root())
                .then(|| files::preserve_family(&marker, root).ok())
                .flatten();
            error.with_recovery_directory(preserved)
        };
        let filename =
            files::read_selector(&marker, |id| layout.snapshot_filename(id)).map_err(|error| {
                match error.kind() {
                    ErrorKind::Damaged => damaged_marker(error),
                    _ => error,
                }
            })?;
        if let Some(filename) = filename {
            let path = directory.join(filename);
            if !files::exists(&path)? {
                return Err(damaged_marker(ErrorKind::Damaged.into()));
            }
            return Ok(path);
        }
        // Legacy backups had a fixed name at first. Any other file without a selector means that
        // the selection was lost, so do not adopt it.
        if has_directory {
            let unselected = match layout {
                Layout::Legacy => files::legacy_backup_only(&directory)?,
                Layout::Native => fs::read_dir(&directory)?.next().transpose()?.is_none(),
            };
            if !unselected {
                return Err(ErrorKind::Damaged.into());
            }
        }
        Ok(directory.join(layout.snapshot_filename(files::LEGACY_BACKUP_STEM)))
    }

    /// Refuse a backup with SQLite sidecars before SQLite can consume them.
    pub(crate) fn require_clean_backup(&self, path: &Path) -> Result<()> {
        let directory = path.parent().unwrap();
        if files::exists(directory)? {
            files::existing_directory(directory)?;
        }
        if files::has_sidecars(path)? {
            let preserved = files::preserve_family(path, self.root())?;
            return Err(Error::from(ErrorKind::Damaged).with_recovery_directory(Some(preserved)));
        }
        Ok(())
    }
}
