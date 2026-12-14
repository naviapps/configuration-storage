use crate::{
    BackupPreparation, BackupSnapshot, Configuration, ErrorCode, Failure, MAXIMUM_PAYLOAD_BYTES,
    Snapshot,
    database::{self, SnapshotRead},
    digest_hex,
    filesystem::{
        self, ACTIVE_BACKUP, ACTIVE_GENERATION, BACKUPS, GENERATIONS, LEGACY_BACKUP_FILE,
    },
    hash_length_prefixed,
    snapshot::VerifiedSnapshot,
};
use sha2::{Digest, Sha256};
use std::{
    ffi::OsStr,
    fs,
    io::Write,
    path::{Path, PathBuf},
};
use uuid::Uuid;

#[cfg(test)]
#[path = "store_tests.rs"]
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

enum BackupPurpose {
    Restore,
    Rotate,
    Rebuild,
}

#[derive(PartialEq, Eq)]
struct BackupRevision {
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

/// The host's policy for the current storage-verified checkpoint.
pub enum CheckpointAction {
    Rotate,
    /// Publish a fresh checkpoint and retain the previous file family.
    Rebuild,
}

/// Thread-safe, file-owned store. Hosts own payload validation and save scheduling.
pub struct ConfigurationStore {
    pub(crate) configuration: Configuration,
    admission: Admission,
}
impl ConfigurationStore {
    /// Open an owned root, or initialize ownership in an empty root.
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
        let store = Self {
            configuration,
            admission,
        };
        match admission {
            Admission::CreateOrOpen => store.initialize()?,
            Admission::ExistingOnly => {
                if !root_exists {
                    return Err(Failure::new(ErrorCode::StoreMissing));
                }
                let _lease = store.lock_existing()?;
            }
        }
        Ok(store)
    }

    fn initialize(&self) -> Result<(), Failure> {
        filesystem::directory(self.root())?;
        let marker = self.root().join("store-owner");
        let owner = self.configuration.owner.as_bytes();
        let unclaimed_entries = || -> Result<bool, Failure> {
            Ok(fs::read_dir(self.root())?
                .any(|item| item.map_or(true, |entry| entry.file_name() != "store.lock")))
        };
        let has_owner = filesystem::exists(&marker)?;
        // Check ownership before creating even a lock file in an established root.
        if has_owner && filesystem::small_file(&marker)? != owner {
            return Err(Failure::new(ErrorCode::OwnerMismatch));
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
            if filesystem::small_file(&marker)? != owner {
                return Err(Failure::new(ErrorCode::OwnerMismatch));
            }
        } else {
            if unclaimed_entries()? {
                return Err(Failure::new(ErrorCode::OwnerMismatch));
            }
            filesystem::publish_new(&marker, owner)?;
        }
        Ok(())
    }

    fn require_existing_owner(&self) -> Result<(), Failure> {
        filesystem::existing_directory(self.root())?;
        let marker = self.root().join("store-owner");
        if !filesystem::exists(&marker)? {
            return Err(Failure::new(ErrorCode::OwnerMismatch));
        }
        let owner = filesystem::small_file(&marker)?;
        if !valid_owner(&owner) {
            return Err(Failure::new(ErrorCode::InvalidStoredData));
        }
        if owner != self.configuration.owner.as_bytes() {
            return Err(Failure::new(ErrorCode::OwnerMismatch));
        }
        Ok(())
    }

    fn lock_existing(&self) -> Result<fs::File, Failure> {
        self.require_existing_owner()?;
        let lease = filesystem::existing_lock(self.root())?;
        self.require_existing_owner()?;
        Ok(lease)
    }

    pub fn configuration(&self) -> &Configuration {
        &self.configuration
    }
    pub(crate) fn root(&self) -> &Path {
        &self.configuration.directory
    }
    pub(crate) fn lock(&self) -> Result<fs::File, Failure> {
        if matches!(self.admission, Admission::ExistingOnly) {
            return self.lock_existing();
        }
        filesystem::existing_directory(self.root())?;
        if filesystem::small_file(&self.root().join("store-owner"))?
            != self.configuration.owner.as_bytes()
        {
            return Err(Failure::new(ErrorCode::OwnerMismatch));
        }
        #[cfg(test)]
        tests::phase(tests::Phase::BeforeOwnedLock);
        let lease = filesystem::lock(self.root())?;
        self.require_existing_owner()?;
        Ok(lease)
    }
    fn selected(&self) -> Result<Option<PathBuf>, Failure> {
        self.selected_excluding_reservation(None)
    }
    fn selected_excluding_reservation(
        &self,
        reservation: Option<&OsStr>,
    ) -> Result<Option<PathBuf>, Failure> {
        let marker = self.root().join(ACTIVE_GENERATION);
        let Some(filename) = filesystem::read_selector(&marker, filesystem::snapshot_filename)?
        else {
            if filesystem::exists(&self.root().join(ACTIVE_BACKUP))? {
                return Err(Failure::new(ErrorCode::InvalidStoredData));
            }
            for name in [GENERATIONS, BACKUPS, "Recovery"] {
                let directory = self.root().join(name);
                if filesystem::exists(&directory)? {
                    filesystem::existing_directory(&directory)?;
                    for entry in fs::read_dir(directory)? {
                        if name == GENERATIONS {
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
            return Ok(None);
        };
        let directory = self.root().join(GENERATIONS);
        filesystem::existing_directory(&directory)?;
        let path = directory.join(filename);
        if !filesystem::exists(&path)? {
            return Err(Failure::new(ErrorCode::InvalidStoredData));
        }
        Ok(Some(path))
    }
    fn preserve_interrupted(&self, path: &Path) -> Result<Option<PathBuf>, Failure> {
        if filesystem::has_sidecars(path)? {
            return filesystem::preserve_family(path, self.root()).map(Some);
        }
        Ok(None)
    }
    fn preserve_error(
        &self,
        mut error: Failure,
        path: &Path,
        original: Option<PathBuf>,
    ) -> Failure {
        if error.recovery_directory.is_none() {
            // SQLite may already have consumed a journal. Expose the completed
            // pre-open capture rather than replacing it with a later copy.
            error.recovery_directory = original.or_else(|| {
                if matches!(
                    error.code,
                    ErrorCode::Busy
                        | ErrorCode::Conflict
                        | ErrorCode::OwnerMismatch
                        | ErrorCode::RawRecoveryLimitExceeded
                        | ErrorCode::UnsupportedFormatVersion
                ) {
                    None
                } else {
                    filesystem::preserve_family(path, self.root()).ok()
                }
            });
        }
        error
    }
    fn with_preserved_family<T>(
        &self,
        path: &Path,
        operation: impl FnOnce() -> Result<T, Failure>,
    ) -> Result<T, Failure> {
        let original = self.preserve_interrupted(path)?;
        operation().map_err(|error| self.preserve_error(error, path, original))
    }
    pub fn load(&self) -> Result<Snapshot, Failure> {
        let _lease = self.lock()?;
        let Some(path) = self.selected()? else {
            return Ok(Snapshot {
                generation: None,
                payload: None,
            });
        };
        self.with_preserved_family(&path, || {
            database::read_snapshot(&path, &self.configuration, SnapshotRead::Live)
        })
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
    ) -> Result<Snapshot, Failure> {
        let generation = self.save_generation(expected_generation, payload)?;
        Ok(Snapshot::initialized(generation, payload))
    }

    /// Atomically save bytes and return the committed generation to the caller.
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
    /// before opening or creating the selected database for writing. A failed check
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
        let _lease = self.lock()?;
        check()?;
        let result = if let Some(path) = self.selected()? {
            self.with_preserved_family(&path, || {
                database::update(&path, &self.configuration, expected_generation, payload)
            })
        } else {
            if expected_generation.is_some() {
                return Err(Failure::new(ErrorCode::Conflict).into());
            }
            self.publish_generation(
                payload,
                SelectorPublication::Create,
                ErrorCode::Conflict,
                |candidate| {
                    if self
                        .selected_excluding_reservation(Some(candidate))?
                        .is_some()
                    {
                        return Err(Failure::new(ErrorCode::Conflict));
                    }
                    Ok(())
                },
            )
        };
        result.map_err(E::from)
    }
    fn backup_path(&self) -> Result<PathBuf, Failure> {
        self.backup_path_at(self.root())
    }
    fn backup_path_at(&self, root: &Path) -> Result<PathBuf, Failure> {
        let directory = root.join(BACKUPS);
        if filesystem::exists(&directory)? {
            filesystem::existing_directory(&directory)?;
        }
        let marker = root.join(ACTIVE_BACKUP);
        let filename =
            filesystem::read_selector(&marker, filesystem::snapshot_filename).map_err(|error| {
                if error.code == ErrorCode::InvalidStoredData {
                    self.invalid_backup_selection_at(root)
                } else {
                    error
                }
            })?;
        if let Some(filename) = filename {
            let path = directory.join(filename);
            if !filesystem::exists(&path)? {
                return Err(self.invalid_backup_selection_at(root));
            }
            return Ok(path);
        }
        // Existing fixed-name checkpoints remain readable until the first fresh
        // publication. Selection loss must not silently adopt a retained file.
        if filesystem::exists(&directory)? && !filesystem::legacy_backup_only(&directory)? {
            return Err(Failure::new(ErrorCode::InvalidStoredData));
        }
        Ok(directory.join(LEGACY_BACKUP_FILE))
    }
    fn invalid_backup_selection_at(&self, root: &Path) -> Failure {
        let mut error = Failure::new(ErrorCode::InvalidStoredData);
        // Never expose a recovery location inside a temporary review mirror.
        if root == self.root() {
            error.recovery_directory =
                filesystem::preserve_family(&root.join(ACTIVE_BACKUP), root).ok();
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
            self.read_backup_projected(Some(&current), |_, _, _, matches| matches)?;
        if !matches {
            return Err(Failure::new(ErrorCode::Conflict));
        }
        Ok(self.backup_snapshot(current.into_snapshot(), modified_at, &revision))
    }
    fn read_backup_projected<T>(
        &self,
        current: Option<&VerifiedSnapshot>,
        project: impl FnOnce(String, &[u8], &BackupRevision, bool) -> T,
    ) -> Result<(T, f64, BackupRevision), Failure> {
        let path = self.backup_path()?;
        self.require_clean_backup_path(&path)?;
        if !filesystem::exists(&path)? {
            return Err(Failure::new(ErrorCode::BackupMissing));
        }
        let revision = self.backup_revision()?;
        // Decode the same privately verified selector and family that the
        // returned token attests, then reject changes still visible after capture.
        let (snapshot, modified_at) = self
            .capture_backup_path(&path, &revision, current, |generation, payload, matches| {
                project(generation, payload, &revision, matches)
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
        snapshot: Snapshot,
        modified_at: f64,
        revision: &BackupRevision,
    ) -> BackupSnapshot {
        let token = self.backup_token(
            BackupPurpose::Restore,
            snapshot.generation.as_deref().unwrap_or_default(),
            revision,
        );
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
    /// raw selection (marker and SQLite family). Refresh after any selection change,
    /// including damage or removal; no payload interpretation is used for that binding.
    pub fn read_backup(&self) -> Result<BackupSnapshot, Failure> {
        let _lease = self.lock()?;
        let (snapshot, modified_at, revision) = self
            .read_backup_projected(None, |generation, payload, _, _| {
                Snapshot::initialized(generation, payload)
            })?;
        Ok(self.backup_snapshot(snapshot, modified_at, &revision))
    }

    /// Captures the selected backup's exact opaque bytes (or absence) for host validation.
    /// The expected primary generation is content-bound; preparation never grants an
    /// editing baseline, replaces a checkpoint or interprets either payload.
    pub fn prepare_backup(&self, expected_generation: &str) -> Result<BackupPreparation, Failure> {
        let (capture, revision) = self.capture_checkpoint(expected_generation)?;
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
    /// checkpoint. Storage damage also uses fresh reconstruction.
    pub fn refresh_checkpoint<E: From<Failure>>(
        &self,
        expected_generation: &str,
        validate_existing: impl FnOnce(&Snapshot) -> Result<CheckpointAction, E>,
    ) -> Result<BackupSnapshot, E> {
        let (capture, revision) = self.capture_checkpoint(expected_generation)?;
        let action = match capture {
            Ok(captured) => match captured.snapshot {
                Some((snapshot, _)) => validate_existing(&snapshot)?,
                None => CheckpointAction::Rotate,
            },
            Err(error) if error.code == ErrorCode::InvalidStoredData => CheckpointAction::Rebuild,
            Err(error) => return Err(error.into()),
        };
        match action {
            CheckpointAction::Rotate => self.create_backup(
                expected_generation,
                &self.backup_token(BackupPurpose::Rotate, expected_generation, &revision),
            ),
            CheckpointAction::Rebuild => self.rebuild_backup(
                expected_generation,
                &self.backup_token(BackupPurpose::Rebuild, expected_generation, &revision),
            ),
        }
        .map_err(E::from)
    }

    fn capture_checkpoint(
        &self,
        expected_generation: &str,
    ) -> Result<(Result<CapturedBackup<Snapshot>, Failure>, BackupRevision), Failure> {
        let _lease = self.lock()?;
        self.backup_source(expected_generation, |_| ())?;
        let revision = self.backup_revision()?;
        #[cfg(test)]
        tests::phase(tests::Phase::PreparationAdmitted);
        let captured = self.capture_backup_locked(&revision, None, |generation, payload, _| {
            Snapshot::initialized(generation, payload)
        });
        if captured.is_ok() {
            self.require_backup_revision(&revision, None)?;
        }
        Ok((captured, revision))
    }

    fn capture_backup_locked<T>(
        &self,
        revision: &BackupRevision,
        current: Option<&VerifiedSnapshot>,
        project: impl FnOnce(String, &[u8], bool) -> T,
    ) -> Result<CapturedBackup<T>, Failure> {
        let path = self.backup_path()?;
        self.require_clean_backup_path(&path)?;
        #[cfg(test)]
        tests::phase(tests::Phase::CapturePathResolved);
        self.capture_backup_path(&path, revision, current, project)
    }

    fn capture_backup_path<T>(
        &self,
        path: &Path,
        revision: &BackupRevision,
        current: Option<&VerifiedSnapshot>,
        project: impl FnOnce(String, &[u8], bool) -> T,
    ) -> Result<CapturedBackup<T>, Failure> {
        let workspace = self.stage_backup_for_review(path, revision)?;
        // A matching raw digest can describe an invalid selector or ignore an
        // unselected copied file. Resolve the PRIVATE mirror with the live store's
        // rules before choosing either returned bytes, absence or destination.
        let captured = self.backup_path_at(workspace.path())?;
        self.require_clean_backup_path(&captured)?;
        let path = self
            .root()
            .join(BACKUPS)
            .join(captured.file_name().unwrap());
        if !filesystem::exists(&captured)? {
            return Ok(CapturedBackup {
                path,
                snapshot: None,
            });
        }
        let snapshot = database::with_snapshot(
            &captured,
            &self.configuration,
            current.map_or(SnapshotRead::VerifiedReadOnly, SnapshotRead::CheckpointOf),
            |row, matches| Ok(project(row.generation, row.payload, matches)),
        )
        .map_err(|error| self.preserve_error(error, &path, None))?;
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
        let directory = workspace.path().join(BACKUPS);
        fs::create_dir(&directory)?;
        let marker = self.root().join(ACTIVE_BACKUP);
        if filesystem::exists(&marker)? {
            filesystem::private_new_file(&workspace.path().join(ACTIVE_BACKUP))?
                .write_all(&filesystem::small_file(&marker)?)?;
        }
        filesystem::copy_family_into(path, &directory, false)?;
        // Compare the copied selector AND family to the exact outer revision,
        // including absence. Independent before/after source hashes could accept
        // A -> B (copied and decoded) -> A with a token that only authorizes A.
        if filesystem::backup_fingerprint(workspace.path(), None)? != revision.backup {
            return Err(Failure::new(ErrorCode::BackupChanged));
        }
        Ok(workspace)
    }

    /// Rotates only the checkpoint revision returned by prepare_backup, after host
    /// validation. The token is mandatory even when no backup exists or it already
    /// matches the primary. Reprepare and revalidate after BackupChanged.
    pub fn create_backup(
        &self,
        expected_generation: &str,
        token: &str,
    ) -> Result<BackupSnapshot, Failure> {
        let _lease = self.lock()?;
        let revision = self.backup_revision()?;
        if self.backup_token(BackupPurpose::Rotate, expected_generation, &revision) != token {
            return Err(Failure::new(ErrorCode::BackupChanged));
        }
        #[cfg(test)]
        tests::phase(tests::Phase::RotationAdmitted);
        let current = self.backup_source(expected_generation, |row| row.into_owned())?;
        // The comparison and replacement path must use the same captured raw
        // revision. Re-resolving a live selector after review could
        // retain path B while an A -> B -> A selector change passes validation.
        let captured =
            self.capture_backup_locked(&revision, Some(&current), |_, _, matches| matches)?;
        #[cfg(test)]
        tests::phase(tests::Phase::RotationCaptured);
        let replace = match captured.snapshot {
            Some((true, modified_at)) => {
                #[cfg(test)]
                tests::phase(tests::Phase::BeforeRotationPublication);
                self.require_backup_revision(&revision, None)?;
                return Ok(self.backup_snapshot(current.into_snapshot(), modified_at, &revision));
            }
            Some((false, _)) => Some(captured.path),
            None => None,
        };
        self.publish_backup(current, replace.as_deref(), &revision)
    }

    fn backup_source<T>(
        &self,
        expected_generation: &str,
        project: impl FnOnce(VerifiedSnapshot<&[u8]>) -> T,
    ) -> Result<T, Failure> {
        let source = self
            .selected()?
            .ok_or_else(|| Failure::new(ErrorCode::NotInitialized))?;
        let current = self.with_preserved_family(&source, || {
            database::with_snapshot(
                &source,
                &self.configuration,
                SnapshotRead::VerifiedReadOnly,
                |row, _| Ok((row.generation == expected_generation).then(|| project(row))),
            )
        })?;
        current.ok_or_else(|| Failure::new(ErrorCode::Conflict))
    }

    fn publish_backup(
        &self,
        current: VerifiedSnapshot,
        replace: Option<&Path>,
        revision: &BackupRevision,
    ) -> Result<BackupSnapshot, Failure> {
        let directory = self.root().join(BACKUPS);
        filesystem::directory(&directory)?;
        let temporary = tempfile::Builder::new()
            .prefix(".backup-")
            .make_in(self.root(), filesystem::private_new_file)?;
        let temporary = temporary.into_temp_path();
        database::initialize_checkpoint(&temporary, &self.configuration, &current)?;
        let matches_current = database::with_snapshot(
            &temporary,
            &self.configuration,
            SnapshotRead::CheckpointOf(&current),
            |_, matches| Ok(matches),
        )?;
        if !matches_current {
            return Err(Failure::new(ErrorCode::Conflict));
        }
        if let Some(destination) = replace {
            // Ordinary checkpoint rotation replaces only a verified healthy
            // selection. Reconstruction always takes the fresh-file path below.
            #[cfg(test)]
            tests::phase(tests::Phase::BeforeRotationPublication);
            self.require_backup_revision(revision, None)?;
            filesystem::atomic_replace(&temporary, destination)?;
            return self.acknowledge_checkpoint(current);
        }
        Self::publish_fresh_database(
            temporary,
            None,
            &directory,
            &self.root().join(ACTIVE_BACKUP),
            ErrorCode::BackupChanged,
            |reserved| {
                #[cfg(test)]
                tests::phase(tests::Phase::FreshBackupStaged);
                #[cfg(test)]
                tests::phase(tests::Phase::BeforeRotationPublication);
                self.require_backup_revision(revision, Some(reserved))?;
                Ok(SelectorPublication::Replace)
            },
            || self.acknowledge_checkpoint(current),
        )
    }

    fn fresh_database_matches(path: &Path, digest: [u8; 32]) -> Result<bool, Failure> {
        Ok(filesystem::file_digest(path)? == Some(digest) && !filesystem::has_sidecars(path)?)
    }

    fn discard_unselected_database(marker: &Path, id: &str, path: &Path, digest: [u8; 32]) {
        // A sync error can follow publication. Retain ambiguous selections or
        // any file that no longer matches the exclusively published main file.
        let unselected = match filesystem::exists(marker) {
            Ok(false) => true,
            Ok(true) => filesystem::small_file(marker).is_ok_and(|bytes| bytes != id.as_bytes()),
            Err(_) => false,
        };
        if unselected && Self::fresh_database_matches(path, digest) == Ok(true) {
            let _ = fs::remove_file(path);
            let _ = filesystem::sync_directory(path.parent().unwrap());
        }
    }

    fn backup_revision(&self) -> Result<BackupRevision, Failure> {
        self.backup_revision_with_reservation(None)
    }

    fn backup_revision_with_reservation(
        &self,
        reservation: Option<&OsStr>,
    ) -> Result<BackupRevision, Failure> {
        Ok(BackupRevision {
            primary: filesystem::selection_fingerprint(self.root())?,
            backup: filesystem::backup_fingerprint(self.root(), reservation)?,
        })
    }

    fn require_backup_revision(
        &self,
        revision: &BackupRevision,
        reservation: Option<&OsStr>,
    ) -> Result<(), Failure> {
        if &self.backup_revision_with_reservation(reservation)? != revision {
            return Err(Failure::new(ErrorCode::BackupChanged));
        }
        Ok(())
    }

    fn review_backup_for_rebuild(&self, revision: &BackupRevision) -> Result<(), Failure> {
        let filesystem::BackupSelection::Checkpoint(name) = &revision.backup.selection else {
            return Ok(());
        };
        let path = self.root().join(BACKUPS).join(name);
        let workspace = self.stage_backup_for_review(&path, revision)?;
        let captured = workspace.path().join(BACKUPS).join(name);
        // Foreign owners and newer formats can still be readable with a journal or WAL.
        // SQLite may recover only this verified private copy, leaving the old family intact.
        match database::with_snapshot(
            &captured,
            &self.configuration,
            SnapshotRead::InspectionCopy,
            |_, _| Ok(()),
        ) {
            Ok(_) => Ok(()),
            Err(error) if error.code == ErrorCode::InvalidStoredData => Ok(()),
            Err(error) => Err(error),
        }
    }

    /// Host-selected reconstruction, bound to the exact primary and raw checkpoint.
    /// This does not grant editing permission or replace any retained backup family.
    pub fn prepare_backup_rebuild(&self, expected_generation: &str) -> Result<String, Failure> {
        let _lease = self.lock()?;
        self.backup_source(expected_generation, |_| ())?;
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
        let _lease = self.lock()?;
        let revision = self.backup_revision()?;
        if self.backup_token(BackupPurpose::Rebuild, expected_generation, &revision) != token {
            return Err(Failure::new(ErrorCode::BackupChanged));
        }
        #[cfg(test)]
        tests::phase(tests::Phase::ReconstructionAdmitted);
        let current = self.backup_source(expected_generation, |row| row.into_owned())?;
        self.review_backup_for_rebuild(&revision)?;
        if let filesystem::BackupSelection::DamagedMarker(digest) = &revision.backup.selection {
            let marker = self.root().join(ACTIVE_BACKUP);
            let captured = filesystem::preserve_family(&marker, self.root())?;
            #[cfg(test)]
            tests::phase(tests::Phase::ReconstructionMarkerCaptured);
            // Preserve the exact damaged selector authorized by this token.
            filesystem::validate_captured_selector(
                &captured.join(ACTIVE_BACKUP),
                *digest,
                ErrorCode::BackupChanged,
            )?;
        }
        self.publish_backup(current, None, &revision)
    }
    /// Binds host-validated caller bytes to the current raw selection, including damage.
    /// This does not advance an editing baseline or permit a later changed payload.
    pub fn prepare_restore(&self, payload: &[u8]) -> Result<String, Failure> {
        self.validate_payload_size(payload)?;
        let _lease = self.lock()?;
        self.prepare_restore_locked(payload)
    }

    pub(super) fn prepare_restore_locked(&self, payload: &[u8]) -> Result<String, Failure> {
        let revision = filesystem::selection_fingerprint(self.root())?;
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
    pub fn restore_snapshot(&self, payload: &[u8], token: &str) -> Result<Snapshot, Failure> {
        self.validate_payload_size(payload)?;
        let _lease = self.lock()?;
        let revision = filesystem::selection_fingerprint(self.root())?;
        if self.restore_token(payload, &revision) != token {
            return Err(Failure::new(ErrorCode::RestoreChanged));
        }
        let validate = || {
            if filesystem::selection_fingerprint(self.root())? != revision {
                return Err(Failure::new(ErrorCode::RestoreChanged));
            }
            Ok(())
        };
        let generation = self.restore_payload_locked(
            payload,
            revision.selector_digest,
            ErrorCode::RestoreChanged,
            validate,
        )?;
        Ok(Snapshot::initialized(generation, payload))
    }
    fn restore_payload_locked(
        &self,
        payload: &[u8],
        selector_digest: Option<[u8; 32]>,
        changed: ErrorCode,
        validate: impl Fn() -> Result<(), Failure>,
    ) -> Result<String, Failure> {
        let selector = self.root().join(ACTIVE_GENERATION);
        #[cfg(test)]
        tests::phase(tests::Phase::RestoreAdmitted);
        if let Some(digest) = selector_digest {
            if !filesystem::exists(&selector)? {
                return Err(Failure::new(changed));
            }
            // Retained databases alone cannot recover the exact old selection,
            // especially when its marker is malformed. Preserve it before any
            // new generation is prepared; capture failure must leave selection intact.
            let captured = filesystem::preserve_family(&selector, self.root())?;
            #[cfg(test)]
            tests::phase(tests::Phase::RestoreSelectorCaptured);
            filesystem::validate_captured_selector(
                &captured.join(ACTIVE_GENERATION),
                digest,
                changed,
            )?;
        }
        let publication = if selector_digest.is_some() {
            SelectorPublication::Replace
        } else {
            SelectorPublication::Create
        };
        self.publish_generation(payload, publication, changed, |_| validate())
    }

    fn publish_generation(
        &self,
        payload: &[u8],
        publication: SelectorPublication,
        changed: ErrorCode,
        validate: impl FnOnce(&OsStr) -> Result<(), Failure>,
    ) -> Result<String, Failure> {
        let directory = self.root().join(GENERATIONS);
        filesystem::directory(&directory)?;
        let staging = tempfile::Builder::new()
            .prefix(filesystem::GENERATION_STAGE_PREFIX)
            .rand_bytes(filesystem::GENERATION_STAGE_RANDOM_LENGTH)
            .tempdir_in(&directory)?;
        let named = tempfile::Builder::new()
            .prefix(filesystem::GENERATION_STAGE_DATABASE_PREFIX)
            .rand_bytes(filesystem::GENERATION_STAGE_RANDOM_LENGTH)
            .make_in(staging.path(), filesystem::private_new_file)?;
        let (file, temporary) = named.into_parts();
        drop(file);
        let generation = database::initialize(&temporary, &self.configuration, payload)?;
        filesystem::sync_file(&temporary)?;
        Self::publish_fresh_database(
            temporary,
            Some(staging),
            &directory,
            &self.root().join(ACTIVE_GENERATION),
            changed,
            |reserved| {
                #[cfg(test)]
                tests::phase(tests::Phase::FreshGenerationStaged);
                self.require_existing_owner()?;
                validate(reserved)?;
                Ok(publication)
            },
            || Ok(generation),
        )
    }

    /// Publish one privately prepared database. Check the caller's approval with the
    /// reservation present, then verify the exact bytes immediately before selection.
    fn publish_fresh_database<T>(
        temporary: tempfile::TempPath,
        staging: Option<tempfile::TempDir>,
        directory: &Path,
        selector: &Path,
        changed: ErrorCode,
        validate: impl FnOnce(&OsStr) -> Result<SelectorPublication, Failure>,
        readback: impl FnOnce() -> Result<T, Failure>,
    ) -> Result<T, Failure> {
        let digest = filesystem::file_digest(&temporary)?.ok_or_else(|| Failure::new(changed))?;
        let id = Uuid::new_v4().to_string();
        let filename = filesystem::snapshot_filename(&id);
        let candidate = directory.join(&filename);
        let staged_selector = filesystem::staged_file(selector, id.as_bytes())?.into_temp_path();
        filesystem::persist_new(temporary, &candidate)?;
        drop(staging);
        let result = (|| {
            filesystem::sync_directory(directory)?;
            let publication = validate(OsStr::new(&filename))?;
            if !Self::fresh_database_matches(&candidate, digest)? {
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
            readback()
        })();
        if result.is_err() {
            Self::discard_unselected_database(selector, &id, &candidate, digest);
        }
        result
    }
    /// Restores to a new retained file only while both the validated backup and raw
    /// active selection still match the supplied token. Changes return BackupChanged.
    pub fn restore_backup(&self, validated_token: &str) -> Result<Snapshot, Failure> {
        let _lease = self.lock()?;
        let (payload, _, revision) =
            self.read_backup_projected(None, |generation, payload, revision, _| {
                (self.backup_token(BackupPurpose::Restore, &generation, revision)
                    == validated_token)
                    .then(|| payload.to_vec())
            })?;
        let payload = payload.ok_or_else(|| Failure::new(ErrorCode::BackupChanged))?;
        let generation = self.restore_payload_locked(
            &payload,
            revision.primary.selector_digest,
            ErrorCode::BackupChanged,
            || {
                // The first private copy verified the payload for this exact revision.
                if let Err(error) = self.require_backup_revision(&revision, None) {
                    // Diagnose the changed checkpoint and preserve any raw damage.
                    self.read_backup_projected(None, |_, _, _, _| ())?;
                    return Err(error);
                }
                Ok(())
            },
        )?;
        Ok(Snapshot {
            generation: Some(generation),
            payload: Some(payload),
        })
    }
}
