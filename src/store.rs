use crate::{
    Error, ErrorKind, Generation, MAX_PAYLOAD_BYTES, Result, Snapshot,
    files::{self, Layout},
    format,
    publish::{Publication, Source},
    snapshot::Record,
};
use std::{
    ffi::OsStr,
    fs,
    path::{Path, PathBuf},
    sync::{Mutex, PoisonError},
};

pub(crate) const OWNER_MARKER: &str = "store-owner";
const NATIVE_OWNER_PREFIX: &str = "v2:";

/// Where a store lives, who owns it and how large its payload can be.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Options {
    /// An absolute directory used by nothing but this store.
    pub directory: PathBuf,
    /// A stable ID of the application, such as its bundle ID. Uses 1 to 1024 ASCII letters,
    /// digits, dots, underscores and hyphens.
    pub owner: String,
    /// The largest payload to read or write, up to [`MAX_PAYLOAD_BYTES`].
    pub max_payload_bytes: usize,
}

impl Options {
    /// Options with the largest payload limit.
    pub fn new(directory: impl Into<PathBuf>, owner: impl Into<String>) -> Self {
        Self {
            directory: directory.into(),
            owner: owner.into(),
            max_payload_bytes: MAX_PAYLOAD_BYTES,
        }
    }
}

/// A directory that holds one configuration document.
///
/// Each call takes the store's file lock without waiting, so concurrent use by other threads or
/// processes can fail with [`ErrorKind::Busy`].
#[derive(Debug)]
pub struct Store {
    pub(crate) options: Options,
    /// The last backup the caller accepted.
    accepted_backup: Mutex<Option<Generation>>,
}

impl Store {
    /// Open a store, or claim an empty or missing directory for a new one.
    pub fn open(options: Options) -> Result<Self> {
        let (store, _) = Self::resolve(options)?;
        store.initialize()?;
        Ok(store)
    }

    /// Open a store without creating anything.
    ///
    /// Fails with [`ErrorKind::StoreNotFound`] if the directory does not exist.
    pub fn open_existing(options: Options) -> Result<Self> {
        let (store, exists) = Self::resolve(options)?;
        if !exists {
            return Err(ErrorKind::StoreNotFound.into());
        }
        drop(store.lock()?);
        Ok(store)
    }

    fn resolve(mut options: Options) -> Result<(Self, bool)> {
        if !valid_owner(options.owner.as_bytes())
            || !(1..=MAX_PAYLOAD_BYTES).contains(&options.max_payload_bytes)
        {
            return Err(ErrorKind::InvalidInput.into());
        }
        let (root, exists) = files::resolve_root(&options.directory)?;
        options.directory = root;
        let store = Self {
            options,
            accepted_backup: Mutex::default(),
        };
        Ok((store, exists))
    }

    fn initialize(&self) -> Result<()> {
        files::directory(self.root())?;
        let marker = self.root().join(OWNER_MARKER);
        let check_owner = || -> Result<()> {
            let owner = files::small_file(&marker)?;
            if owner == self.native_owner().as_bytes() {
                Ok(())
            } else if owner == self.options.owner.as_bytes() {
                Layout::Legacy.require_decoder().map(drop)
            } else {
                Err(ErrorKind::OwnerMismatch.into())
            }
        };
        let has_unclaimed_entries = || -> Result<bool> {
            Ok(fs::read_dir(self.root())?
                .any(|item| item.map_or(true, |entry| entry.file_name() != files::LOCK_FILE)))
        };
        let has_owner = files::exists(&marker)?;
        // Check ownership before creating even a lock file in an established root.
        if has_owner {
            check_owner()?;
        }
        let _lock = if !has_owner && has_unclaimed_entries()? {
            if !files::exists(&self.root().join(files::LOCK_FILE))? {
                return Err(ErrorKind::OwnerMismatch.into());
            }
            // An initializer may be staging ownership under an existing live lock.
            // Never create a lock in a root containing unclaimed data.
            files::existing_lock(self.root())?
        } else {
            files::lock(self.root())?
        };
        if files::exists(&marker)? {
            check_owner()
        } else if has_unclaimed_entries()? {
            Err(ErrorKind::OwnerMismatch.into())
        } else {
            files::publish_new(&marker, self.native_owner().as_bytes())
        }
    }

    /// The resolved directory of the store.
    pub fn directory(&self) -> &Path {
        &self.options.directory
    }

    pub(crate) fn root(&self) -> &Path {
        &self.options.directory
    }

    pub(crate) fn native_owner(&self) -> String {
        [NATIVE_OWNER_PREFIX, &self.options.owner].concat()
    }

    pub(crate) fn layout(&self) -> Result<Layout> {
        files::existing_directory(self.root())?;
        let marker = self.root().join(OWNER_MARKER);
        if !files::exists(&marker)? {
            return Err(ErrorKind::OwnerMismatch.into());
        }
        let marker = files::small_file(&marker)?;
        let (owner, layout) = match marker.strip_prefix(NATIVE_OWNER_PREFIX.as_bytes()) {
            Some(owner) => (owner, Layout::Native),
            None => (marker.as_slice(), Layout::Legacy),
        };
        if !valid_owner(owner) {
            return Err(ErrorKind::Damaged.into());
        }
        if owner != self.options.owner.as_bytes() {
            return Err(ErrorKind::OwnerMismatch.into());
        }
        layout.require_decoder()
    }

    pub(crate) fn lock(&self) -> Result<(files::StoreLock, Layout)> {
        self.layout()?;
        #[cfg(test)]
        crate::tests::phase(crate::tests::Phase::BeforeOwnedLock);
        let lock = files::existing_lock(self.root())?;
        Ok((lock, self.layout()?))
    }

    /// Read the current payload, or `None` if nothing has been saved yet.
    ///
    /// Fails if data exists but cannot be verified. Do not treat that as an empty store.
    pub fn load(&self) -> Result<Option<Snapshot>> {
        let (_lock, layout) = self.lock()?;
        self.selected(layout)?
            .map(|path| Ok(self.read_primary(&path, layout)?.into_snapshot()))
            .transpose()
    }

    /// Read the current payload unless it still has the `known` generation.
    ///
    /// The stored bytes are verified either way. Fails with [`ErrorKind::NotInitialized`] if the
    /// store is empty.
    pub fn load_if_changed(&self, known: &Generation) -> Result<Option<Snapshot>> {
        let (_lock, layout) = self.lock()?;
        let path = self.selected_primary(layout)?;
        match layout {
            Layout::Native => format::read_if_changed(&path, &self.options, known)
                .map_err(|error| self.preserve_error(error, &path)),
            Layout::Legacy => {
                let record = self.read_primary(&path, layout)?;
                Ok((record.generation != *known).then(|| record.into_snapshot()))
            }
        }
    }

    /// Replace the payload atomically and return its new generation.
    ///
    /// `expected` is the generation the edit started from, or `None` for the first save. If the
    /// store holds anything else, the save fails with [`ErrorKind::Conflict`]. Saving the current
    /// bytes again keeps their generation.
    pub fn save(&self, expected: Option<&Generation>, payload: &[u8]) -> Result<Generation> {
        self.save_checked(expected, payload, || Ok(()))
    }

    /// Like [`Store::save`], but run `check` after taking the lock and before writing.
    ///
    /// An error from `check` cancels the save. `check` cannot use this store.
    pub fn save_checked<E: From<Error>>(
        &self,
        expected: Option<&Generation>,
        payload: &[u8],
        check: impl FnOnce() -> Result<(), E>,
    ) -> Result<Generation, E> {
        self.check_payload_size(payload)?;
        let (_lock, _) = self.lock()?;
        check()?;
        self.save_locked(expected, payload).map_err(E::from)
    }

    fn save_locked(&self, expected: Option<&Generation>, payload: &[u8]) -> Result<Generation> {
        let layout = Layout::Native;
        if self.layout()? != layout {
            return Err(ErrorKind::LegacyFormat.into());
        }
        let Some(path) = self.selected(layout)? else {
            if expected.is_some() {
                return Err(ErrorKind::Conflict.into());
            }
            return self.publish_generation(
                layout,
                Source::New(payload),
                Publication::Create,
                ErrorKind::Conflict,
                |reserved| match self.selected_excluding(layout, reserved)? {
                    Some(_) => Err(ErrorKind::Conflict.into()),
                    None => Ok(()),
                },
            );
        };
        let (current, unchanged) =
            format::read_generation_comparing(&path, &self.options, Some(payload))
                .map_err(|error| self.preserve_error(error, &path))?;
        if Some(&current) != expected {
            return Err(ErrorKind::Conflict.into());
        }
        if unchanged {
            return Ok(current);
        }
        let (staged, generation) =
            format::stage_new(path.parent().unwrap(), &self.options, payload, None)?;
        #[cfg(test)]
        crate::tests::phase(crate::tests::Phase::BeforeSaveRevalidation);
        if self.layout()? != layout || self.selected(layout)?.as_deref() != Some(path.as_path()) {
            return Err(ErrorKind::Conflict.into());
        }
        let observed = format::read_generation(&path, &self.options)
            .map_err(|error| self.preserve_error(error, &path))?;
        if observed != current {
            return Err(ErrorKind::Conflict.into());
        }
        files::atomic_replace(&staged, &path)?;
        Ok(generation)
    }

    pub(crate) fn check_payload_size(&self, payload: &[u8]) -> Result<()> {
        if payload.len() > self.options.max_payload_bytes {
            return Err(ErrorKind::InvalidInput.into());
        }
        Ok(())
    }

    pub(crate) fn selected(&self, layout: Layout) -> Result<Option<PathBuf>> {
        self.selected_excluding(layout, None)
    }

    pub(crate) fn selected_primary(&self, layout: Layout) -> Result<PathBuf> {
        Ok(self.selected(layout)?.ok_or(ErrorKind::NotInitialized)?)
    }

    /// Find the selected generation. Without a selector the store counts as empty only if no
    /// other file suggests that data was saved.
    fn selected_excluding(
        &self,
        layout: Layout,
        reserved: Option<&OsStr>,
    ) -> Result<Option<PathBuf>> {
        let marker = self.root().join(layout.active_generation());
        let Some(filename) = files::read_selector(&marker, |id| layout.snapshot_filename(id))?
        else {
            self.require_empty(layout, reserved)?;
            return Ok(None);
        };
        let directory = self.root().join(layout.generations());
        files::existing_directory(&directory)?;
        let path = directory.join(filename);
        if !files::exists(&path)? {
            return Err(ErrorKind::Damaged.into());
        }
        Ok(Some(path))
    }

    fn require_empty(&self, layout: Layout, reserved: Option<&OsStr>) -> Result<()> {
        let mut selectors = vec![layout.active_backup()];
        if layout == Layout::Native {
            // Legacy evidence remains useful for recovery, but cannot authorize a fresh seed.
            selectors.extend([
                Layout::Legacy.active_generation(),
                Layout::Legacy.active_backup(),
            ]);
        }
        for name in selectors {
            if files::exists(&self.root().join(name))? {
                return Err(ErrorKind::Damaged.into());
            }
        }
        let recovery = self.root().join(files::RECOVERY_DIRECTORY);
        if files::exists(&recovery)? {
            files::existing_directory(&recovery)?;
            if fs::read_dir(recovery)?.next().transpose()?.is_some() {
                return Err(ErrorKind::Damaged.into());
            }
        }
        if layout == Layout::Native {
            self.require_no_snapshots(Layout::Legacy, None)?;
        }
        self.require_no_snapshots(layout, reserved)
    }

    fn require_no_snapshots(&self, layout: Layout, reserved: Option<&OsStr>) -> Result<()> {
        for name in [layout.generations(), layout.backups()] {
            let directory = self.root().join(name);
            if !files::exists(&directory)? {
                continue;
            }
            files::existing_directory(&directory)?;
            for entry in fs::read_dir(directory)? {
                let entry = entry?;
                let ignored = name == layout.generations()
                    && (reserved == Some(entry.file_name().as_os_str())
                        || files::is_generation_stage(&entry)?);
                if !ignored {
                    return Err(ErrorKind::Damaged.into());
                }
            }
        }
        Ok(())
    }

    pub(crate) fn read_primary(&self, path: &Path, layout: Layout) -> Result<Record> {
        match layout {
            #[cfg(feature = "legacy-sqlite")]
            Layout::Legacy => {
                crate::legacy::read_captured(path, &self.options, None).map(|(record, _)| record)
            }
            #[cfg(not(feature = "legacy-sqlite"))]
            Layout::Legacy => Err(ErrorKind::LegacyFormat.into()),
            Layout::Native => format::read(path, &self.options),
        }
        .map_err(|error| self.preserve_error(error, path))
    }

    /// Copy the files behind an integrity or I/O error before anything can replace them.
    pub(crate) fn preserve_error(&self, error: Error, path: &Path) -> Error {
        if error.recovery_directory().is_some()
            || !matches!(error.kind(), ErrorKind::Damaged | ErrorKind::Io)
        {
            return error;
        }
        error.with_recovery_directory(files::preserve_family(path, self.root()).ok())
    }

    pub(crate) fn is_accepted_backup(&self, generation: &Generation) -> bool {
        self.accepted_backup
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .as_ref()
            == Some(generation)
    }

    pub(crate) fn accept_backup(&self, generation: &Generation) {
        *self
            .accepted_backup
            .lock()
            .unwrap_or_else(PoisonError::into_inner) = Some(generation.clone());
    }
}

fn valid_owner(bytes: &[u8]) -> bool {
    (1..=1024).contains(&bytes.len())
        && bytes
            .iter()
            .all(|byte| byte.is_ascii_alphanumeric() || b"._-".contains(byte))
}
