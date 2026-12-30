#[cfg(feature = "legacy-sqlite")]
use crate::legacy_sqlite::{self, SnapshotRead};
use crate::{
    BackupPreparation, BackupSnapshot, Configuration, ErrorCode, Failure, InitializedSnapshot,
    MAXIMUM_PAYLOAD_BYTES, Snapshot, digest_hex,
    filesystem::{self, Layout},
    hash_length_prefixed, native_snapshot,
    snapshot::VerifiedSnapshot,
};
use sha2::{Digest, Sha256};
use std::{
    borrow::Cow,
    ffi::OsStr,
    fs,
    io::Write,
    path::{Path, PathBuf},
};
use uuid::Uuid;

#[cfg(feature = "legacy-sqlite")]
mod legacy_migration;

#[cfg(test)]
mod tests;

#[derive(Clone, Copy)]
enum Admission {
    CreateOrOpen,
    ExistingOnly,
}

enum SelectorPublication {
    Create,
    Replace,
}

enum GenerationSource<'a> {
    New(&'a [u8]),
    Preserve(&'a VerifiedSnapshot),
}

enum BackupPurpose {
    Restore,
    Rotate,
    Rebuild,
}

#[derive(Clone, Copy)]
enum CheckpointAdmission {
    AllowLegacy,
    NativeOnly,
}

impl CheckpointAdmission {
    fn check(self, primary: Layout, backup: Layout) -> Result<(), Failure> {
        if matches!(self, Self::NativeOnly)
            && (primary != Layout::Native || backup != Layout::Native)
        {
            return Err(Failure::new(ErrorCode::LegacyMigrationRequired));
        }
        Ok(())
    }
}

#[derive(PartialEq, Eq)]
struct BackupRevision {
    primary_layout: Layout,
    backup_layout: Layout,
    primary: filesystem::SelectionFingerprint,
    backup: filesystem::BackupFingerprint,
}

struct CapturedBackup<T> {
    path: PathBuf,
    snapshot: Option<(T, f64)>,
}

fn valid_owner(bytes: &[u8]) -> bool {
    (1..=1024).contains(&bytes.len())
        && bytes
            .iter()
            .all(|b| b.is_ascii_alphanumeric() || b"._-".contains(b))
}

const OWNER_MARKER: &str = "store-owner";
const NATIVE_OWNER_PREFIX: &str = "v2:";

/// The host's policy for the current storage-verified checkpoint.
pub enum CheckpointAction {
    Rotate,
    /// Publish a fresh checkpoint and retain the previous file family.
    Rebuild,
}

/// Thread-safe, file-owned store. Hosts own payload validation and save scheduling.
pub struct ConfigurationStore {
    pub(crate) configuration: Configuration,
}
impl ConfigurationStore {
    /// Open an owned root, or initialize ownership in an empty root.
    /// Subsequent operations require the existing lock.
    pub fn open(configuration: Configuration) -> Result<Self, Failure> {
        Self::open_with_admission(configuration, Admission::CreateOrOpen)
    }

    /// Open an already owned root without creating the root, owner marker or lock.
    /// Later operations also require the existing lock. Snapshot validation is
    /// deferred to the corresponding load or recovery operation.
    pub fn open_existing(configuration: Configuration) -> Result<Self, Failure> {
        Self::open_with_admission(configuration, Admission::ExistingOnly)
    }

    fn open_with_admission(
        mut configuration: Configuration,
        admission: Admission,
    ) -> Result<Self, Failure> {
        if !valid_owner(configuration.owner.as_bytes())
            || !(1..=MAXIMUM_PAYLOAD_BYTES).contains(&configuration.maximum_payload_bytes)
        {
            return Err(Failure::new(ErrorCode::InvalidConfiguration));
        }
        let (root, root_exists) = filesystem::resolve_root(&configuration.directory)?;
        configuration.directory = root;
        let store = Self { configuration };
        match admission {
            Admission::CreateOrOpen => store.initialize()?,
            Admission::ExistingOnly => {
                if !root_exists {
                    return Err(Failure::new(ErrorCode::StoreMissing));
                }
                let (_lease, _) = store.lock()?;
            }
        }
        Ok(store)
    }

    fn initialize(&self) -> Result<(), Failure> {
        filesystem::directory(self.root())?;
        let marker = self.root().join(OWNER_MARKER);
        let check_owner = || -> Result<(), Failure> {
            let owner = filesystem::small_file(&marker)?;
            if owner == self.native_owner().as_bytes() {
                Ok(())
            } else if owner == self.configuration.owner.as_bytes() {
                Layout::Legacy.require_decoder().map(drop)
            } else {
                Err(Failure::new(ErrorCode::OwnerMismatch))
            }
        };
        let unclaimed_entries = || -> Result<bool, Failure> {
            Ok(fs::read_dir(self.root())?
                .any(|item| item.map_or(true, |entry| entry.file_name() != "store.lock")))
        };
        let has_owner = filesystem::exists(&marker)?;
        // Check ownership before creating even a lock file in an established root.
        if has_owner {
            check_owner()?;
        }
        let _lease = if !has_owner && unclaimed_entries()? {
            if !filesystem::exists(&self.root().join("store.lock"))? {
                return Err(Failure::new(ErrorCode::OwnerMismatch));
            }
            // An initializer may be staging ownership under an existing live lock.
            // Never create a lock in a root containing unclaimed data.
            filesystem::existing_lock(self.root())?
        } else {
            filesystem::lock(self.root())?
        };
        if filesystem::exists(&marker)? {
            check_owner()?;
        } else {
            if unclaimed_entries()? {
                return Err(Failure::new(ErrorCode::OwnerMismatch));
            }
            filesystem::publish_new(&marker, self.native_owner().as_bytes())?;
        }
        Ok(())
    }

    fn native_owner(&self) -> String {
        [NATIVE_OWNER_PREFIX, &self.configuration.owner].concat()
    }

    pub(crate) fn layout(&self) -> Result<Layout, Failure> {
        filesystem::existing_directory(self.root())?;
        let marker = self.root().join(OWNER_MARKER);
        if !filesystem::exists(&marker)? {
            return Err(Failure::new(ErrorCode::OwnerMismatch));
        }
        let marker = filesystem::small_file(&marker)?;
        let (owner, layout) = match marker.strip_prefix(NATIVE_OWNER_PREFIX.as_bytes()) {
            Some(owner) => (owner, Layout::Native),
            None => (marker.as_slice(), Layout::Legacy),
        };
        if !valid_owner(owner) {
            return Err(Failure::new(ErrorCode::InvalidStoredData));
        }
        if owner != self.configuration.owner.as_bytes() {
            return Err(Failure::new(ErrorCode::OwnerMismatch));
        }
        layout.require_decoder()
    }

    pub fn configuration(&self) -> &Configuration {
        &self.configuration
    }
    pub(crate) fn root(&self) -> &Path {
        &self.configuration.directory
    }
    pub(crate) fn lock(&self) -> Result<(filesystem::StoreLock, Layout), Failure> {
        self.layout()?;
        #[cfg(test)]
        tests::phase(tests::Phase::BeforeOwnedLock);
        let lease = filesystem::existing_lock(self.root())?;
        Ok((lease, self.layout()?))
    }
    fn lock_primary(&self) -> Result<(filesystem::StoreLock, Layout, Option<PathBuf>), Failure> {
        let (lease, layout) = self.lock()?;
        let path = self.selected(layout)?;
        Ok((lease, layout, path))
    }
    fn selected(&self, layout: Layout) -> Result<Option<PathBuf>, Failure> {
        self.selected_excluding_reservation(layout, None)
    }
    fn selected_excluding_reservation(
        &self,
        layout: Layout,
        reservation: Option<&OsStr>,
    ) -> Result<Option<PathBuf>, Failure> {
        let marker = self.root().join(layout.active_generation());
        let Some(filename) = filesystem::read_selector(&marker, |id| layout.snapshot_filename(id))?
        else {
            if filesystem::exists(&self.root().join(layout.active_backup()))? {
                return Err(Failure::new(ErrorCode::InvalidStoredData));
            }
            let recovery = self.root().join("Recovery");
            if filesystem::exists(&recovery)? {
                filesystem::existing_directory(&recovery)?;
                if fs::read_dir(recovery)?.next().transpose()?.is_some() {
                    return Err(Failure::new(ErrorCode::InvalidStoredData));
                }
            }
            if layout == Layout::Native {
                // The owner marker committed native selection. Legacy evidence
                // remains useful for recovery, but cannot authorize a fresh seed.
                let legacy = Layout::Legacy;
                for name in [legacy.active_generation(), legacy.active_backup()] {
                    if filesystem::exists(&self.root().join(name))? {
                        return Err(Failure::new(ErrorCode::InvalidStoredData));
                    }
                }
                self.require_unselected_directories(legacy, None)?;
            }
            self.require_unselected_directories(layout, reservation)?;
            return Ok(None);
        };
        let directory = self.root().join(layout.generations());
        filesystem::existing_directory(&directory)?;
        let path = directory.join(filename);
        if !filesystem::exists(&path)? {
            return Err(Failure::new(ErrorCode::InvalidStoredData));
        }
        Ok(Some(path))
    }

    fn require_unselected_directories(
        &self,
        layout: Layout,
        reservation: Option<&OsStr>,
    ) -> Result<(), Failure> {
        for name in [layout.generations(), layout.backups()] {
            let directory = self.root().join(name);
            if filesystem::exists(&directory)? {
                filesystem::existing_directory(&directory)?;
                for entry in fs::read_dir(directory)? {
                    if name == layout.generations() {
                        let entry =
                            entry.map_err(|_| Failure::new(ErrorCode::InvalidStoredData))?;
                        if reservation == Some(entry.file_name().as_os_str())
                            || filesystem::is_generation_stage(&entry)?
                        {
                            continue;
                        }
                    }
                    return Err(Failure::new(ErrorCode::InvalidStoredData));
                }
            }
        }
        Ok(())
    }
    fn preserve_error(&self, mut error: Failure, path: &Path) -> Failure {
        if error.recovery_directory.is_none()
            && !matches!(
                error.code,
                ErrorCode::Busy
                    | ErrorCode::Conflict
                    | ErrorCode::OwnerMismatch
                    | ErrorCode::RawRecoveryLimitExceeded
                    | ErrorCode::UnsupportedFormatVersion
                    | ErrorCode::LegacyMigrationRequired
            )
        {
            error.recovery_directory = filesystem::preserve_family(path, self.root()).ok();
        }
        error
    }
    fn read_primary(
        &self,
        path: &Path,
        layout: Layout,
        _expected_family: Option<[u8; 32]>,
    ) -> Result<VerifiedSnapshot, Failure> {
        match layout {
            #[cfg(feature = "legacy-sqlite")]
            Layout::Legacy => {
                legacy_sqlite::read_captured(path, &self.configuration, _expected_family)
                    .map(|(row, _)| row)
            }
            #[cfg(not(feature = "legacy-sqlite"))]
            Layout::Legacy => Err(Failure::new(ErrorCode::LegacyMigrationRequired)),
            Layout::Native => native_snapshot::read(path, &self.configuration),
        }
        .map_err(|error| self.preserve_error(error, path))
    }
    pub fn load(&self) -> Result<Snapshot, Failure> {
        let (_lease, layout, path) = self.lock_primary()?;
        let Some(path) = path else {
            return Ok(Snapshot::Uninitialized);
        };
        Ok(Snapshot::Initialized(
            self.read_primary(&path, layout, None)?.into_snapshot(),
        ))
    }

    /// Load the current primary if it differs from a previously observed generation.
    ///
    /// Returns `None` only for a fully verified matching generation. An
    /// uninitialized store returns `Some(Snapshot::Uninitialized)`. For a
    /// matching native snapshot, the payload is verified without retaining it.
    /// Selection and verification use one store lease, with the same errors and
    /// recovery behavior as [Self::load].
    pub fn load_if_changed(&self, expected_generation: &str) -> Result<Option<Snapshot>, Failure> {
        let (_lease, layout, path) = self.lock_primary()?;
        let Some(path) = path else {
            return Ok(Some(Snapshot::Uninitialized));
        };
        let snapshot = match layout {
            Layout::Native => {
                native_snapshot::read_if_changed(&path, &self.configuration, expected_generation)
                    .map_err(|error| self.preserve_error(error, &path))?
            }
            Layout::Legacy => {
                let record = self.read_primary(&path, layout, None)?;
                (record.generation != expected_generation).then(|| record.into_snapshot())
            }
        };
        Ok(snapshot.map(Snapshot::Initialized))
    }
    fn validate_payload_size(&self, payload: &[u8]) -> Result<(), Failure> {
        if payload.len() > self.configuration.maximum_payload_bytes {
            return Err(Failure::new(ErrorCode::InvalidConfiguration));
        }
        Ok(())
    }
    pub fn save(
        &self,
        expected_generation: Option<&str>,
        payload: &[u8],
    ) -> Result<InitializedSnapshot, Failure> {
        let generation = self.save_generation(expected_generation, payload)?;
        Ok(InitializedSnapshot::new(generation, payload))
    }

    /// Atomically save bytes and return the committed generation to the caller.
    /// A legacy store requires explicit migration before saving.
    pub fn save_generation(
        &self,
        expected_generation: Option<&str>,
        payload: &[u8],
    ) -> Result<String, Failure> {
        self.save_generation_checked(expected_generation, payload, || Ok(()))
    }

    /// Check a host precondition under the store lease before saving opaque bytes.
    ///
    /// The check runs once after validating the arguments and acquiring the lease,
    /// before opening or creating the selected snapshot for writing. A failed check
    /// returns the host's error without attempting the save. The check should not
    /// call into this store. The lease coordinates only users of this store.
    pub fn save_generation_checked<E: From<Failure>>(
        &self,
        expected_generation: Option<&str>,
        payload: &[u8],
        check: impl FnOnce() -> Result<(), E>,
    ) -> Result<String, E> {
        self.validate_payload_size(payload)?;
        if expected_generation.is_some_and(|value| {
            value.len() != 64
                || !value
                    .bytes()
                    .all(|byte| byte.is_ascii_digit() || (b'a'..=b'f').contains(&byte))
        }) {
            return Err(Failure::new(ErrorCode::InvalidConfiguration).into());
        }
        let (_lease, _) = self.lock()?;
        check()?;
        self.save_locked(expected_generation, payload)
            .map_err(E::from)
    }

    fn save_locked(&self, expected: Option<&str>, payload: &[u8]) -> Result<String, Failure> {
        let layout = Layout::Native;
        if self.layout()? != layout {
            return Err(Failure::new(ErrorCode::LegacyMigrationRequired));
        }
        let changed = ErrorCode::Conflict;
        if let Some(path) = self.selected(layout)? {
            let (current, matches) = native_snapshot::read_generation_comparing_payload(
                &path,
                &self.configuration,
                Some(payload),
            )
            .map_err(|error| self.preserve_error(error, &path))?;
            if Some(current.as_str()) != expected {
                return Err(Failure::new(changed));
            }
            if matches {
                return Ok(current);
            }
            let (temporary, generation) = native_snapshot::stage_new(
                path.parent().unwrap(),
                &self.configuration,
                payload,
                None,
            )?;
            #[cfg(test)]
            tests::phase(tests::Phase::BeforeSaveRevalidation);
            if self.layout()? != layout || self.selected(layout)?.as_deref() != Some(path.as_path())
            {
                return Err(Failure::new(changed));
            }
            let observed = native_snapshot::read_generation(&path, &self.configuration)
                .map_err(|error| self.preserve_error(error, &path))?;
            if Some(observed.as_str()) != expected {
                return Err(Failure::new(changed));
            }
            filesystem::atomic_replace(&temporary, &path)?;
            return Ok(generation);
        }
        if expected.is_some() {
            return Err(Failure::new(changed));
        }
        self.publish_generation(
            layout,
            GenerationSource::New(payload),
            SelectorPublication::Create,
            changed,
            |reservation| {
                if self
                    .selected_excluding_reservation(layout, reservation)?
                    .is_some()
                {
                    return Err(Failure::new(changed));
                }
                Ok(())
            },
        )
    }
    fn backup_path_at(&self, root: &Path, layout: Layout) -> Result<PathBuf, Failure> {
        let directory = root.join(layout.backups());
        if filesystem::exists(&directory)? {
            filesystem::existing_directory(&directory)?;
        }
        let marker = root.join(layout.active_backup());
        let filename = filesystem::read_selector(&marker, |id| layout.snapshot_filename(id))
            .map_err(|error| {
                if error.code == ErrorCode::InvalidStoredData {
                    self.invalid_backup_selection_at(root, &marker)
                } else {
                    error
                }
            })?;
        if let Some(filename) = filename {
            let path = directory.join(filename);
            if !filesystem::exists(&path)? {
                return Err(self.invalid_backup_selection_at(root, &marker));
            }
            return Ok(path);
        }
        // Existing fixed-name checkpoints remain readable until the first fresh
        // publication. Selection loss must not silently adopt a retained file.
        if filesystem::exists(&directory)? {
            let unselected = match layout {
                Layout::Legacy => filesystem::legacy_backup_only(&directory)?,
                Layout::Native => fs::read_dir(&directory)?.next().transpose()?.is_none(),
            };
            if !unselected {
                return Err(Failure::new(ErrorCode::InvalidStoredData));
            }
        }
        Ok(directory.join(layout.snapshot_filename(filesystem::LEGACY_BACKUP_STEM)))
    }
    fn invalid_backup_selection_at(&self, root: &Path, marker: &Path) -> Failure {
        let mut error = Failure::new(ErrorCode::InvalidStoredData);
        // Never expose a recovery location inside a temporary review mirror.
        if root == self.root() {
            error.recovery_directory = filesystem::preserve_family(marker, root).ok();
        }
        error
    }
    fn require_clean_backup_path(&self, path: &Path) -> Result<(), Failure> {
        if filesystem::exists(path.parent().unwrap())? {
            filesystem::existing_directory(path.parent().unwrap())?;
        }
        if filesystem::has_sidecars(path)? {
            // Never let SQLite consume this evidence or attach it to a new main file.
            let mut error = Failure::new(ErrorCode::InvalidStoredData);
            error.recovery_directory = Some(filesystem::preserve_family(path, self.root())?);
            return Err(error);
        }
        Ok(())
    }
    fn acknowledge_checkpoint(&self, current: VerifiedSnapshot) -> Result<BackupSnapshot, Failure> {
        #[cfg(test)]
        tests::phase(tests::Phase::BackupPublished);
        let (matches, modified_at, revision) =
            self.read_backup_projected(|generation, payload, _| {
                current.matches(&generation, &payload)
            })?;
        if !matches {
            return Err(Failure::new(ErrorCode::Conflict));
        }
        Ok(self.backup_snapshot(current.into_snapshot(), modified_at, &revision))
    }
    fn read_backup_projected<T>(
        &self,
        project: impl FnOnce(String, Cow<'_, [u8]>, &BackupRevision) -> T,
    ) -> Result<(T, f64, BackupRevision), Failure> {
        let revision = self.backup_revision()?;
        let path = self.backup_path_at(self.root(), revision.backup_layout)?;
        self.require_clean_backup_path(&path)?;
        if !filesystem::exists(&path)? {
            return Err(Failure::new(ErrorCode::BackupMissing));
        }
        // Decode the same privately verified selector and family that the
        // returned token attests, then reject changes still visible after capture.
        let (snapshot, modified_at) = self
            .capture_backup_path(&path, &revision, |generation, payload| {
                project(generation, payload, &revision)
            })?
            .snapshot
            .ok_or_else(|| Failure::new(ErrorCode::BackupChanged))?;
        #[cfg(test)]
        tests::phase(tests::Phase::ReadBackupCaptured);
        self.require_backup_revision(&revision, None)?;
        Ok((snapshot, modified_at, revision))
    }

    fn backup_snapshot(
        &self,
        snapshot: InitializedSnapshot,
        modified_at: f64,
        revision: &BackupRevision,
    ) -> BackupSnapshot {
        let token = self.backup_token(BackupPurpose::Restore, &snapshot.generation, revision);
        BackupSnapshot {
            snapshot,
            token,
            modified_at,
        }
    }

    fn backup_token(
        &self,
        purpose: BackupPurpose,
        generation: &str,
        revision: &BackupRevision,
    ) -> String {
        let mut identity = Sha256::new();
        identity.update(match purpose {
            BackupPurpose::Restore => b"configuration-storage-backup-restore-v2\0".as_slice(),
            BackupPurpose::Rotate => b"configuration-storage-backup-rotation-v2\0".as_slice(),
            BackupPurpose::Rebuild => b"configuration-storage-backup-rebuild-v2\0".as_slice(),
        });
        // The verified generation already binds the payload checksum. The raw
        // fingerprints bind that review to the exact on-disk selections.
        hash_length_prefixed(&mut identity, self.configuration.owner.as_bytes());
        hash_length_prefixed(&mut identity, generation.as_bytes());
        identity.update(revision.primary.digest);
        identity.update(revision.backup.digest);
        digest_hex(identity.finalize().into())
    }
    /// Returns bytes for host validation and a token binding the backup plus the current
    /// raw selection. Refresh after any selection change,
    /// including damage or removal; no payload interpretation is used for that binding.
    pub fn read_backup(&self) -> Result<BackupSnapshot, Failure> {
        let (_lease, _) = self.lock()?;
        let (snapshot, modified_at, revision) =
            self.read_backup_projected(|generation, payload, _| {
                InitializedSnapshot::new(generation, payload.into_owned())
            })?;
        Ok(self.backup_snapshot(snapshot, modified_at, &revision))
    }

    /// Captures the selected backup's exact opaque bytes (or absence) for host validation.
    /// The expected primary generation is content-bound; preparation never grants an
    /// editing baseline, replaces a checkpoint or interprets either payload.
    pub fn prepare_backup(&self, expected_generation: &str) -> Result<BackupPreparation, Failure> {
        let (capture, revision) =
            self.capture_checkpoint(expected_generation, CheckpointAdmission::AllowLegacy)?;
        let captured = capture?;
        let token = self.backup_token(BackupPurpose::Rotate, expected_generation, &revision);
        Ok(BackupPreparation {
            backup: captured.snapshot.map(|(snapshot, modified_at)| {
                self.backup_snapshot(snapshot, modified_at, &revision)
            }),
            token,
        })
    }

    /// Refresh the checkpoint from a known primary generation. The host reviews
    /// opaque checkpoint bytes outside the storage lease. Its decision stays
    /// bound to that capture, including when a fresh file must retain the old
    /// checkpoint. Storage damage also uses fresh reconstruction. Legacy storage
    /// requires explicit migration or recovery before ordinary refresh.
    pub fn refresh_checkpoint<E: From<Failure>>(
        &self,
        expected_generation: &str,
        validate_existing: impl FnOnce(&InitializedSnapshot) -> Result<CheckpointAction, E>,
    ) -> Result<BackupSnapshot, E> {
        let (capture, revision) =
            self.capture_checkpoint(expected_generation, CheckpointAdmission::NativeOnly)?;
        match capture {
            Ok(CapturedBackup { path, snapshot }) => {
                let (reviewed, action) = match snapshot {
                    Some((snapshot, _)) => {
                        let action = validate_existing(&snapshot)?;
                        (Some((path, snapshot)), action)
                    }
                    None => (None, CheckpointAction::Rotate),
                };
                if matches!(action, CheckpointAction::Rotate) {
                    let (_lease, _) = self.lock()?;
                    self.require_backup_revision(&revision, None)?;
                    return self
                        .rotate_checkpoint(expected_generation, &revision, reviewed)
                        .map_err(E::from);
                }
            }
            Err(error) if error.code == ErrorCode::InvalidStoredData => {}
            Err(error) => return Err(error.into()),
        }
        self.rebuild_backup(
            expected_generation,
            &self.backup_token(BackupPurpose::Rebuild, expected_generation, &revision),
        )
        .map_err(E::from)
    }

    fn capture_checkpoint(
        &self,
        expected_generation: &str,
        admission: CheckpointAdmission,
    ) -> Result<
        (
            Result<CapturedBackup<InitializedSnapshot>, Failure>,
            BackupRevision,
        ),
        Failure,
    > {
        let (_lease, layout) = self.lock()?;
        let revision = match admission {
            CheckpointAdmission::AllowLegacy => {
                self.require_backup_source_generation(expected_generation, layout)?;
                self.backup_revision()?
            }
            CheckpointAdmission::NativeOnly => {
                let revision = self.backup_revision_with_reservation(None, admission)?;
                self.require_backup_source_generation(
                    expected_generation,
                    revision.primary_layout,
                )?;
                revision
            }
        };
        #[cfg(test)]
        tests::phase(tests::Phase::PreparationAdmitted);
        let captured = self.capture_backup_locked(&revision, |generation, payload| {
            InitializedSnapshot::new(generation, payload.into_owned())
        });
        if captured.is_ok() {
            self.require_backup_revision(&revision, None)?;
        }
        Ok((captured, revision))
    }

    fn capture_backup_locked<T>(
        &self,
        revision: &BackupRevision,
        project: impl FnOnce(String, Cow<'_, [u8]>) -> T,
    ) -> Result<CapturedBackup<T>, Failure> {
        let path = self.backup_path_at(self.root(), revision.backup_layout)?;
        self.require_clean_backup_path(&path)?;
        #[cfg(test)]
        tests::phase(tests::Phase::CapturePathResolved);
        self.capture_backup_path(&path, revision, project)
    }

    fn capture_backup_path<T>(
        &self,
        path: &Path,
        revision: &BackupRevision,
        project: impl FnOnce(String, Cow<'_, [u8]>) -> T,
    ) -> Result<CapturedBackup<T>, Failure> {
        let workspace = self.stage_backup_for_review(path, revision)?;
        // A matching raw digest can describe an invalid selector or ignore an
        // unselected copied file. Resolve the PRIVATE mirror with the live store's
        // rules before choosing either returned bytes, absence or destination.
        let captured = self.backup_path_at(workspace.path(), revision.backup_layout)?;
        self.require_clean_backup_path(&captured)?;
        let path = self
            .root()
            .join(revision.backup_layout.backups())
            .join(captured.file_name().unwrap());
        if !filesystem::exists(&captured)? {
            return Ok(CapturedBackup {
                path,
                snapshot: None,
            });
        }
        let snapshot = match revision.backup_layout {
            #[cfg(feature = "legacy-sqlite")]
            Layout::Legacy => legacy_sqlite::with_snapshot(
                &captured,
                &self.configuration,
                SnapshotRead::VerifiedReadOnly,
                |row| Ok(project(row.generation, Cow::Borrowed(row.payload))),
            ),
            #[cfg(not(feature = "legacy-sqlite"))]
            Layout::Legacy => Err(Failure::new(ErrorCode::LegacyMigrationRequired)),
            Layout::Native => native_snapshot::read(&captured, &self.configuration)
                .map(|row| project(row.generation, Cow::Owned(row.payload))),
        }
        .map_err(|error| self.preserve_error(error, &path))?;
        let modified_at = filesystem::modification_time(&fs::metadata(&path)?)?;
        Ok(CapturedBackup {
            path,
            snapshot: Some((snapshot, modified_at)),
        })
    }

    fn stage_backup_for_review(
        &self,
        path: &Path,
        revision: &BackupRevision,
    ) -> Result<tempfile::TempDir, Failure> {
        let workspace = tempfile::Builder::new()
            .prefix("configuration-backup-review-")
            .tempdir()?;
        let layout = revision.backup_layout;
        let directory = workspace.path().join(layout.backups());
        fs::create_dir(&directory)?;
        let marker = self.root().join(layout.active_backup());
        if filesystem::exists(&marker)? {
            filesystem::private_new_file(&workspace.path().join(layout.active_backup()))?
                .write_all(&filesystem::small_file(&marker)?)?;
        }
        filesystem::copy_family_into(path, &directory, false)?;
        // Compare the copied selector AND family to the exact outer revision,
        // including absence. Independent before/after source hashes could accept
        // A -> B (copied and decoded) -> A with a token that only authorizes A.
        if filesystem::backup_fingerprint_at(workspace.path(), None, layout)? != revision.backup {
            return Err(Failure::new(ErrorCode::BackupChanged));
        }
        Ok(workspace)
    }

    /// Rotates only the checkpoint revision returned by prepare_backup, after host
    /// validation. The token is mandatory even when no backup exists or it already
    /// matches the primary. Reprepare and revalidate after BackupChanged. Legacy
    /// storage requires explicit migration or recovery before rotation.
    pub fn create_backup(
        &self,
        expected_generation: &str,
        token: &str,
    ) -> Result<BackupSnapshot, Failure> {
        let (_lease, _) = self.lock()?;
        let revision = self.backup_revision()?;
        if self.backup_token(BackupPurpose::Rotate, expected_generation, &revision) != token {
            return Err(Failure::new(ErrorCode::BackupChanged));
        }
        self.rotate_checkpoint(expected_generation, &revision, None)
    }

    fn rotate_checkpoint(
        &self,
        expected_generation: &str,
        revision: &BackupRevision,
        reviewed: Option<(PathBuf, InitializedSnapshot)>,
    ) -> Result<BackupSnapshot, Failure> {
        CheckpointAdmission::NativeOnly.check(revision.primary_layout, revision.backup_layout)?;
        #[cfg(test)]
        tests::phase(tests::Phase::RotationAdmitted);
        let current = self.backup_source(expected_generation, revision.primary_layout)?;
        // Keep the comparison and replacement target bound to the same private capture.
        let captured = match reviewed {
            Some((path, snapshot)) => {
                // Live selection can reject entries outside the raw fingerprint.
                let selected = self.backup_path_at(self.root(), revision.backup_layout)?;
                self.require_clean_backup_path(&selected)?;
                if selected != path {
                    return Err(Failure::new(ErrorCode::BackupChanged));
                }
                // A file with identical bytes may now have a different modification time.
                let metadata = filesystem::open_regular(&path)?.metadata()?;
                let matches = current.matches(&snapshot.generation, &snapshot.payload);
                CapturedBackup {
                    path,
                    snapshot: Some((matches, filesystem::modification_time(&metadata)?)),
                }
            }
            None => self.capture_backup_locked(revision, |generation, payload| {
                current.matches(&generation, &payload)
            })?,
        };
        #[cfg(test)]
        tests::phase(tests::Phase::RotationCaptured);
        let replace = match captured.snapshot {
            Some((true, modified_at)) => {
                #[cfg(test)]
                tests::phase(tests::Phase::BeforeRotationPublication);
                self.require_backup_revision(revision, None)?;
                return Ok(self.backup_snapshot(current.into_snapshot(), modified_at, revision));
            }
            Some(_) => Some(captured.path),
            None => None,
        };
        self.publish_backup(current, replace.as_deref(), revision)
    }

    fn backup_source_path(&self, layout: Layout) -> Result<PathBuf, Failure> {
        self.selected(layout)?
            .ok_or_else(|| Failure::new(ErrorCode::NotInitialized))
    }

    fn require_backup_source_generation(
        &self,
        expected_generation: &str,
        layout: Layout,
    ) -> Result<(), Failure> {
        if layout == Layout::Legacy {
            return self.backup_source(expected_generation, layout).map(drop);
        }
        let source = self.backup_source_path(layout)?;
        let generation = native_snapshot::read_generation(&source, &self.configuration)
            .map_err(|error| self.preserve_error(error, &source))?;
        if generation != expected_generation {
            return Err(Failure::new(ErrorCode::Conflict));
        }
        Ok(())
    }

    fn backup_source(
        &self,
        expected_generation: &str,
        layout: Layout,
    ) -> Result<VerifiedSnapshot, Failure> {
        let source = self.backup_source_path(layout)?;
        let current = self.read_primary(&source, layout, None)?;
        if current.generation != expected_generation {
            return Err(Failure::new(ErrorCode::Conflict));
        }
        Ok(current)
    }

    fn publish_backup(
        &self,
        current: VerifiedSnapshot,
        replace: Option<&Path>,
        revision: &BackupRevision,
    ) -> Result<BackupSnapshot, Failure> {
        let layout = Layout::Native;
        let directory = self.root().join(layout.backups());
        filesystem::directory(&directory)?;
        let mut digest = Sha256::new();
        let temporary = native_snapshot::stage_checkpoint(
            self.root(),
            &self.configuration,
            &current,
            replace.is_none().then_some(&mut digest),
        )?;
        if let Some(destination) = replace {
            // Ordinary checkpoint rotation replaces only a verified healthy
            // selection. Reconstruction always takes the fresh-file path below.
            #[cfg(test)]
            tests::phase(tests::Phase::BeforeRotationPublication);
            self.require_backup_revision(revision, None)?;
            filesystem::atomic_replace(&temporary, destination)?;
            return self.acknowledge_checkpoint(current);
        }
        Self::publish_fresh_snapshot(
            (temporary, digest.finalize().into()),
            &directory,
            &self.root().join(layout.active_backup()),
            ErrorCode::BackupChanged,
            |reserved| {
                #[cfg(test)]
                tests::phase(tests::Phase::FreshBackupStaged);
                #[cfg(test)]
                tests::phase(tests::Phase::BeforeRotationPublication);
                self.require_backup_revision(revision, Some(reserved))?;
                Ok(SelectorPublication::Replace)
            },
            |_, _| self.acknowledge_checkpoint(current),
        )
    }

    fn upgrade_before_checkpoint(
        &self,
        current: &VerifiedSnapshot,
        revision: &BackupRevision,
    ) -> Result<BackupRevision, Failure> {
        let changed = ErrorCode::BackupChanged;
        let validate = || {
            self.require_backup_revision(revision, None)?;
            if filesystem::has_backup_evidence(self.root(), Layout::Native, None)? {
                return Err(Failure::new(changed));
            }
            Ok(())
        };
        validate()?;
        let backup_layout = filesystem::backup_layout(self.root(), None, Layout::Native)?;
        let backup = filesystem::backup_fingerprint_at(self.root(), None, backup_layout)?;
        // A failed checkpoint can be retried after this cutover. The active
        // payload and editing generation stay the same, as does the old backup.
        self.publish_generation(
            Layout::Legacy,
            GenerationSource::Preserve(current),
            SelectorPublication::Create,
            changed,
            |_| validate(),
        )?;
        let migrated = self.backup_revision()?;
        if migrated.backup_layout != backup_layout || migrated.backup != backup {
            return Err(Failure::new(changed));
        }
        self.require_backup_source_generation(&current.generation, Layout::Native)?;
        Ok(migrated)
    }

    fn fresh_snapshot_matches(path: &Path, digest: [u8; 32]) -> Result<bool, Failure> {
        Ok(filesystem::file_digest(path)? == Some(digest) && !filesystem::has_sidecars(path)?)
    }

    fn discard_unselected_snapshot(marker: &Path, id: &str, path: &Path, digest: [u8; 32]) {
        // A sync error can follow publication. Retain ambiguous selections or
        // any file that no longer matches the exclusively published main file.
        let unselected = match filesystem::exists(marker) {
            Ok(false) => true,
            Ok(true) => filesystem::small_file(marker).is_ok_and(|bytes| bytes != id.as_bytes()),
            Err(_) => false,
        };
        if unselected && Self::fresh_snapshot_matches(path, digest) == Ok(true) {
            let _ = fs::remove_file(path);
            let _ = filesystem::sync_directory(path.parent().unwrap());
        }
    }

    fn backup_revision(&self) -> Result<BackupRevision, Failure> {
        self.backup_revision_with_reservation(None, CheckpointAdmission::AllowLegacy)
    }

    fn backup_revision_with_reservation(
        &self,
        reservation: Option<&OsStr>,
        admission: CheckpointAdmission,
    ) -> Result<BackupRevision, Failure> {
        let primary_layout = self.layout()?;
        let backup_layout = filesystem::backup_layout(self.root(), reservation, primary_layout)?;
        admission.check(primary_layout, backup_layout)?;
        Ok(BackupRevision {
            primary_layout,
            backup_layout: backup_layout.require_decoder()?,
            primary: filesystem::selection_fingerprint_at(self.root(), primary_layout)?,
            backup: filesystem::backup_fingerprint_at(self.root(), reservation, backup_layout)?,
        })
    }

    fn require_backup_revision(
        &self,
        revision: &BackupRevision,
        reservation: Option<&OsStr>,
    ) -> Result<(), Failure> {
        if &self.backup_revision_with_reservation(reservation, CheckpointAdmission::AllowLegacy)?
            != revision
        {
            return Err(Failure::new(ErrorCode::BackupChanged));
        }
        Ok(())
    }

    fn review_backup_for_rebuild(&self, revision: &BackupRevision) -> Result<(), Failure> {
        let filesystem::BackupSelection::Checkpoint(name) = &revision.backup.selection else {
            return Ok(());
        };
        let layout = revision.backup_layout;
        let path = self.root().join(layout.backups()).join(name);
        let workspace = self.stage_backup_for_review(&path, revision)?;
        let captured = workspace.path().join(layout.backups()).join(name);
        // Foreign owners and newer formats can still be readable with a journal or WAL.
        // SQLite may recover only this verified private copy, leaving the old family intact.
        let reviewed = match layout {
            #[cfg(feature = "legacy-sqlite")]
            Layout::Legacy => legacy_sqlite::with_snapshot(
                &captured,
                &self.configuration,
                SnapshotRead::InspectionCopy,
                |_| Ok(()),
            ),
            #[cfg(not(feature = "legacy-sqlite"))]
            Layout::Legacy => Err(Failure::new(ErrorCode::LegacyMigrationRequired)),
            Layout::Native => {
                native_snapshot::read_generation(&captured, &self.configuration).map(drop)
            }
        };
        match reviewed {
            Ok(_) => Ok(()),
            Err(error) if error.code == ErrorCode::InvalidStoredData => Ok(()),
            Err(error) => Err(error),
        }
    }

    /// Host-selected reconstruction, bound to the exact primary and raw checkpoint.
    /// This does not grant editing permission or replace any retained backup family.
    pub fn prepare_backup_rebuild(&self, expected_generation: &str) -> Result<String, Failure> {
        let (_lease, layout) = self.lock()?;
        self.require_backup_source_generation(expected_generation, layout)?;
        let revision = self.backup_revision()?;
        #[cfg(test)]
        tests::phase(tests::Phase::ReconstructionAdmitted);
        self.review_backup_for_rebuild(&revision)?;
        self.require_backup_revision(&revision, None)?;
        Ok(self.backup_token(BackupPurpose::Rebuild, expected_generation, &revision))
    }

    /// Selects a fresh verified checkpoint and retains the entire previous family.
    /// Foreign owners and unsupported readable formats remain refused.
    pub fn rebuild_backup(
        &self,
        expected_generation: &str,
        token: &str,
    ) -> Result<BackupSnapshot, Failure> {
        let (_lease, _) = self.lock()?;
        let revision = self.backup_revision()?;
        if self.backup_token(BackupPurpose::Rebuild, expected_generation, &revision) != token {
            return Err(Failure::new(ErrorCode::BackupChanged));
        }
        #[cfg(test)]
        tests::phase(tests::Phase::ReconstructionAdmitted);
        let current = self.backup_source(expected_generation, revision.primary_layout)?;
        self.review_backup_for_rebuild(&revision)?;
        if let filesystem::BackupSelection::DamagedMarker(digest) = &revision.backup.selection {
            let marker_name = revision.backup_layout.active_backup();
            let marker = self.root().join(marker_name);
            let captured = filesystem::preserve_family(&marker, self.root())?;
            #[cfg(test)]
            tests::phase(tests::Phase::ReconstructionMarkerCaptured);
            // Preserve the exact damaged selector authorized by this token.
            filesystem::validate_captured_selector(
                &captured.join(marker_name),
                *digest,
                ErrorCode::BackupChanged,
            )?;
        }
        let revision = if revision.primary_layout == Layout::Legacy {
            self.upgrade_before_checkpoint(&current, &revision)?
        } else {
            revision
        };
        self.publish_backup(current, None, &revision)
    }
    /// Binds host-validated caller bytes to the current raw selection, including damage.
    /// This does not advance an editing baseline or permit a later changed payload.
    pub fn prepare_restore(&self, payload: &[u8]) -> Result<String, Failure> {
        self.validate_payload_size(payload)?;
        let (_lease, layout) = self.lock()?;
        self.prepare_restore_locked(layout, payload)
    }

    pub(super) fn prepare_restore_locked(
        &self,
        layout: Layout,
        payload: &[u8],
    ) -> Result<String, Failure> {
        let revision = filesystem::selection_fingerprint_at(self.root(), layout)?;
        Ok(self.restore_token(payload, &revision))
    }

    fn restore_token(&self, payload: &[u8], revision: &filesystem::SelectionFingerprint) -> String {
        let mut token = Sha256::new();
        token.update(b"configuration-storage-host-restore-v1\0");
        for bytes in [self.configuration.owner.as_bytes(), payload] {
            hash_length_prefixed(&mut token, bytes);
        }
        token.update(revision.digest);
        digest_hex(token.finalize().into())
    }
    /// Restores exactly the reviewed bytes into a fresh generation while retaining originals.
    /// Re-review after either caller bytes or the raw selection changes.
    pub fn restore_snapshot(
        &self,
        payload: &[u8],
        token: &str,
    ) -> Result<InitializedSnapshot, Failure> {
        let generation = self.restore_snapshot_generation(payload, token)?;
        Ok(InitializedSnapshot::new(generation, payload))
    }

    /// Restores the reviewed bytes into a fresh generation and returns its ID.
    /// Re-review after either caller bytes or the raw selection changes.
    pub fn restore_snapshot_generation(
        &self,
        payload: &[u8],
        token: &str,
    ) -> Result<String, Failure> {
        self.validate_payload_size(payload)?;
        let (_lease, layout) = self.lock()?;
        let revision = filesystem::selection_fingerprint_at(self.root(), layout)?;
        if self.restore_token(payload, &revision) != token {
            return Err(Failure::new(ErrorCode::RestoreChanged));
        }
        let validate = || {
            if filesystem::selection_fingerprint_at(self.root(), layout)? != revision {
                return Err(Failure::new(ErrorCode::RestoreChanged));
            }
            Ok(())
        };
        self.restore_payload_locked(
            layout,
            payload,
            revision.selector_digest,
            ErrorCode::RestoreChanged,
            validate,
        )
    }
    fn restore_payload_locked(
        &self,
        layout: Layout,
        payload: &[u8],
        selector_digest: Option<[u8; 32]>,
        changed: ErrorCode,
        validate: impl Fn() -> Result<(), Failure>,
    ) -> Result<String, Failure> {
        let marker_name = layout.active_generation();
        let selector = self.root().join(marker_name);
        #[cfg(test)]
        tests::phase(tests::Phase::RestoreAdmitted);
        if let Some(digest) = selector_digest {
            if !filesystem::exists(&selector)? {
                return Err(Failure::new(changed));
            }
            // Retained snapshots alone cannot recover the exact old selection,
            // especially when its marker is malformed. Preserve it before any
            // new generation is prepared; capture failure must leave selection intact.
            let captured = filesystem::preserve_family(&selector, self.root())?;
            #[cfg(test)]
            tests::phase(tests::Phase::RestoreSelectorCaptured);
            filesystem::validate_captured_selector(&captured.join(marker_name), digest, changed)?;
        }
        let publication = if selector_digest.is_some() {
            SelectorPublication::Replace
        } else {
            SelectorPublication::Create
        };
        self.publish_generation(
            layout,
            GenerationSource::New(payload),
            publication,
            changed,
            |_| validate(),
        )
    }

    fn publish_generation(
        &self,
        source_layout: Layout,
        source: GenerationSource<'_>,
        publication: SelectorPublication,
        changed: ErrorCode,
        validate: impl Fn(Option<&OsStr>) -> Result<(), Failure>,
    ) -> Result<String, Failure> {
        let layout = Layout::Native;
        let directory = self.root().join(layout.generations());
        let selector = self.root().join(layout.active_generation());
        filesystem::directory(&directory)?;
        let staging = tempfile::Builder::new()
            .prefix(filesystem::GENERATION_STAGE_PREFIX)
            .rand_bytes(filesystem::GENERATION_STAGE_RANDOM_LENGTH)
            .tempdir_in(&directory)?;
        let mut digest = Sha256::new();
        let (temporary, generation) = match source {
            GenerationSource::Preserve(row) => (
                native_snapshot::stage_checkpoint(
                    staging.path(),
                    &self.configuration,
                    row,
                    Some(&mut digest),
                )?,
                row.generation.clone(),
            ),
            GenerationSource::New(payload) => native_snapshot::stage_new(
                staging.path(),
                &self.configuration,
                payload,
                Some(&mut digest),
            )?,
        };
        Self::publish_fresh_snapshot(
            (temporary, digest.finalize().into()),
            &directory,
            &selector,
            changed,
            |reserved| {
                drop(staging);
                #[cfg(test)]
                tests::phase(tests::Phase::FreshGenerationStaged);
                if self.layout()? != source_layout {
                    return Err(Failure::new(changed));
                }
                validate(Some(reserved))?;
                if source_layout == Layout::Legacy {
                    // A previously interrupted upgrade may have staged another
                    // native selection. Its snapshot remains available for recovery.
                    Ok(if filesystem::exists(&selector)? {
                        SelectorPublication::Replace
                    } else {
                        SelectorPublication::Create
                    })
                } else {
                    Ok(publication)
                }
            },
            |candidate, digest| {
                if source_layout == Layout::Legacy {
                    #[cfg(test)]
                    tests::phase(tests::Phase::BeforeNativeOwnerPublication);
                    let marker = self.root().join(OWNER_MARKER);
                    let owner = filesystem::staged_file(&marker, self.native_owner().as_bytes())?
                        .into_temp_path();
                    if self.layout()? != source_layout {
                        return Err(Failure::new(changed));
                    }
                    validate(None)?;
                    let selected = filesystem::read_selector(&selector, |id| {
                        directory.join(layout.snapshot_filename(id))
                    })?;
                    if selected.as_deref() != Some(candidate)
                        || !Self::fresh_snapshot_matches(candidate, digest)?
                    {
                        return Err(Failure::new(changed));
                    }
                    // Committing ownership selects the native namespace. Until
                    // this rename, even a complete native snapshot is inactive.
                    filesystem::atomic_replace(&owner, &marker)?;
                }
                Ok(generation)
            },
        )
    }

    /// Publish one privately prepared snapshot. Check the caller's approval with the
    /// reservation present, then verify the exact bytes immediately before selection.
    fn publish_fresh_snapshot<T>(
        (temporary, digest): (tempfile::TempPath, [u8; 32]),
        directory: &Path,
        selector: &Path,
        changed: ErrorCode,
        validate: impl FnOnce(&OsStr) -> Result<SelectorPublication, Failure>,
        readback: impl FnOnce(&Path, [u8; 32]) -> Result<T, Failure>,
    ) -> Result<T, Failure> {
        filesystem::require_staged_file(&temporary, changed)?;
        let id = Uuid::new_v4().to_string();
        let filename = Layout::Native.snapshot_filename(&id);
        let candidate = directory.join(&filename);
        let staged_selector = filesystem::staged_file(selector, id.as_bytes())?.into_temp_path();
        filesystem::persist_new(temporary, &candidate)?;
        let result = (|| {
            filesystem::sync_directory(directory)?;
            let publication = validate(OsStr::new(&filename))?;
            if !Self::fresh_snapshot_matches(&candidate, digest)? {
                return Err(Failure::new(changed));
            }
            match publication {
                SelectorPublication::Create => {
                    #[cfg(test)]
                    tests::phase(tests::Phase::BeforeInitialSelectorPublication);
                    filesystem::persist_new(staged_selector, selector).map_err(|error| {
                        if error.kind() == std::io::ErrorKind::AlreadyExists {
                            Failure::new(changed)
                        } else {
                            error.into()
                        }
                    })?;
                    filesystem::sync_directory(selector.parent().unwrap())?;
                }
                SelectorPublication::Replace => {
                    filesystem::atomic_replace(&staged_selector, selector)?
                }
            }
            readback(&candidate, digest)
        })();
        if result.is_err() {
            Self::discard_unselected_snapshot(selector, &id, &candidate, digest);
        }
        result
    }
    /// Restores to a new retained file only while both the validated backup and raw
    /// active selection still match the supplied token. Changes return BackupChanged.
    pub fn restore_backup(&self, validated_token: &str) -> Result<InitializedSnapshot, Failure> {
        let (_lease, _) = self.lock()?;
        let (payload, _, revision) =
            self.read_backup_projected(|generation, payload, revision| {
                (self.backup_token(BackupPurpose::Restore, &generation, revision)
                    == validated_token)
                    .then(|| payload.into_owned())
            })?;
        let payload = payload.ok_or_else(|| Failure::new(ErrorCode::BackupChanged))?;
        let generation = self.restore_payload_locked(
            revision.primary_layout,
            &payload,
            revision.primary.selector_digest,
            ErrorCode::BackupChanged,
            || {
                // The first private copy verified the payload for this exact revision.
                if let Err(error) = self.require_backup_revision(&revision, None) {
                    // Diagnose the changed checkpoint and preserve any raw damage.
                    self.read_backup_projected(|_, _, _| ())?;
                    return Err(error);
                }
                Ok(())
            },
        )?;
        Ok(InitializedSnapshot {
            generation,
            payload,
        })
    }
}
