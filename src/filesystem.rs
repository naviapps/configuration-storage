use crate::{ErrorCode, Failure, MAXIMUM_RAW_RECOVERY_BYTES, digest_hex, hash_length_prefixed};
use sha2::{Digest, Sha256};
use std::{
    collections::BTreeSet,
    ffi::OsStr,
    fs::{self, File, OpenOptions},
    io::{Read, Write},
    path::{Component, Path, PathBuf},
    time::UNIX_EPOCH,
};
use uuid::Uuid;

pub(crate) const GENERATION_STAGE_PREFIX: &str = ".generation-";
pub(crate) const GENERATION_STAGE_DATABASE_PREFIX: &str = ".tmp";
pub(crate) const GENERATION_STAGE_RANDOM_LENGTH: usize = 6;
pub(crate) const LEGACY_BACKUP_FILE: &str = "snapshot.sqlite";
pub(crate) const LEGACY_BACKUP_STEM: &str = "snapshot";

const SNAPSHOT_SUFFIX: &str = ".sqlite";
const NATIVE_SNAPSHOT_SUFFIX: &str = ".snapshot";
const SIDECAR_SUFFIXES: [&str; 3] = ["-journal", "-wal", "-shm"];
const SMALL_FILE_LIMIT: usize = 4096;

/// The old names stay reserved so an older process can never select a native file.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum Layout {
    Legacy,
    Native,
}

impl Layout {
    pub(crate) fn require_decoder(self) -> Result<Self, Failure> {
        if self == Self::Legacy && !cfg!(feature = "legacy-sqlite") {
            return Err(Failure::new(ErrorCode::LegacyMigrationRequired));
        }
        Ok(self)
    }

    pub(crate) fn generations(self) -> &'static str {
        match self {
            Self::Legacy => "Generations",
            Self::Native => "GenerationsV2",
        }
    }

    pub(crate) fn backups(self) -> &'static str {
        match self {
            Self::Legacy => "Backups",
            Self::Native => "BackupsV2",
        }
    }

    pub(crate) fn active_generation(self) -> &'static str {
        match self {
            Self::Legacy => "active-generation",
            Self::Native => "active-generation-v2",
        }
    }

    pub(crate) fn active_backup(self) -> &'static str {
        match self {
            Self::Legacy => "active-backup",
            Self::Native => "active-backup-v2",
        }
    }

    fn suffix(self) -> &'static str {
        match self {
            Self::Legacy => SNAPSHOT_SUFFIX,
            Self::Native => NATIVE_SNAPSHOT_SUFFIX,
        }
    }

    pub(crate) fn snapshot_filename(self, stem: &str) -> String {
        [stem, self.suffix()].concat()
    }

    pub(crate) fn snapshot_stem(self, filename: &str) -> Option<&str> {
        filename.strip_suffix(self.suffix())
    }
}

/// A legacy checkpoint remains reviewable until the first native checkpoint
/// is published. After that, a lost native selector must not revive stale data.
pub(crate) fn backup_layout(
    root: &Path,
    reservation: Option<&OsStr>,
    store_layout: Layout,
) -> Result<Layout, Failure> {
    if store_layout == Layout::Legacy {
        return Ok(Layout::Legacy);
    }
    for layout in [Layout::Native, Layout::Legacy] {
        if has_backup_evidence(root, layout, reservation)? {
            return Ok(layout);
        }
    }
    Ok(Layout::Native)
}

pub(crate) fn has_backup_evidence(
    root: &Path,
    layout: Layout,
    reservation: Option<&OsStr>,
) -> Result<bool, Failure> {
    if exists(&root.join(layout.active_backup()))? {
        return Ok(true);
    }
    let directory = root.join(layout.backups());
    if exists(&directory)? {
        existing_directory(&directory)?;
        for entry in fs::read_dir(directory)? {
            let entry = entry?;
            if layout == Layout::Legacy && is_desktop_metadata(&entry, &entry.file_name())? {
                continue;
            }
            if layout != Layout::Native || Some(entry.file_name().as_os_str()) != reservation {
                return Ok(true);
            }
        }
    }
    Ok(false)
}

pub(crate) fn private_new_file(path: &Path) -> std::io::Result<File> {
    let mut options = OpenOptions::new();
    options.write(true).create_new(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.mode(0o600);
    }
    options.open(path)
}

pub(crate) fn regular(path: &Path) -> Result<(), Failure> {
    let metadata = fs::symlink_metadata(path)?;
    if !metadata.is_file() || metadata.is_symlink() {
        return Err(Failure::new(ErrorCode::InvalidStoredData));
    }
    Ok(())
}
/// Open without following a replaced final link or blocking on a substituted FIFO.
pub(crate) fn open_regular(path: &Path) -> Result<File, Failure> {
    open_regular_with(path, Failure::from)
}

fn open_regular_with(
    path: &Path,
    map_io: impl Fn(std::io::Error) -> Failure,
) -> Result<File, Failure> {
    if !fs::symlink_metadata(path).map_err(&map_io)?.is_file() {
        return Err(Failure::new(ErrorCode::InvalidStoredData));
    }
    let mut options = OpenOptions::new();
    options.read(true);
    no_follow(&mut options);
    let file = options.open(path).map_err(&map_io)?;
    validate_regular_handle(&file, map_io)?;
    Ok(file)
}

fn no_follow(options: &mut OpenOptions) {
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK | libc::O_NOCTTY);
    }
    #[cfg(windows)]
    {
        use std::os::windows::fs::OpenOptionsExt;
        use windows_sys::Win32::Storage::FileSystem::FILE_FLAG_OPEN_REPARSE_POINT;
        options.custom_flags(FILE_FLAG_OPEN_REPARSE_POINT);
    }
}

fn validate_regular_handle(
    file: &File,
    map_io: impl Fn(std::io::Error) -> Failure,
) -> Result<(), Failure> {
    let metadata = file.metadata().map_err(map_io)?;
    #[cfg(windows)]
    reject_reparse_point(&metadata)?;
    if !metadata.is_file() {
        return Err(Failure::new(ErrorCode::InvalidStoredData));
    }
    Ok(())
}

#[cfg(windows)]
fn reject_reparse_point(metadata: &fs::Metadata) -> Result<(), Failure> {
    use std::os::windows::fs::MetadataExt;
    use windows_sys::Win32::Storage::FileSystem::FILE_ATTRIBUTE_REPARSE_POINT;
    if metadata.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT != 0 {
        return Err(Failure::new(ErrorCode::InvalidStoredData));
    }
    Ok(())
}
/// Distinguishes absence from unreadable entries and dangling symlinks.
pub(crate) fn exists(path: &Path) -> Result<bool, Failure> {
    match fs::symlink_metadata(path) {
        Ok(_) => Ok(true),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(false),
        Err(error) => Err(error.into()),
    }
}

pub(crate) fn valid_absolute_path(path: &Path) -> bool {
    path.is_absolute()
        && !path.as_os_str().as_encoded_bytes().contains(&0)
        && !path.components().any(|part| part == Component::ParentDir)
}

/// Resolves host parent aliases and reports whether the root was observed to exist.
pub(crate) fn resolve_root(path: &Path) -> Result<(PathBuf, bool), Failure> {
    if !valid_absolute_path(path) {
        return Err(Failure::new(ErrorCode::InvalidConfiguration));
    }
    // Strip trailing separators and `.` before checking the root itself for links.
    let supplied: PathBuf = path.components().collect();
    let mut ancestor = supplied.as_path();
    let mut missing = Vec::new();
    loop {
        if exists(ancestor)? {
            let root_exists = missing.is_empty();
            if root_exists {
                existing_directory(ancestor)?;
            }
            let mut resolved = fs::canonicalize(ancestor)?;
            existing_directory(&resolved)?;
            for component in missing.into_iter().rev() {
                resolved.push(component);
            }
            return Ok((resolved, root_exists));
        }
        missing.push(
            ancestor
                .file_name()
                .ok_or_else(|| Failure::new(ErrorCode::InvalidConfiguration))?,
        );
        ancestor = ancestor
            .parent()
            .ok_or_else(|| Failure::new(ErrorCode::InvalidConfiguration))?;
    }
}
pub(crate) fn directory(path: &Path) -> Result<(), Failure> {
    if exists(path)? {
        return existing_directory(path);
    }
    let parent = path
        .parent()
        .ok_or_else(|| Failure::new(ErrorCode::InvalidConfiguration))?;
    directory(parent)?;
    let created = {
        #[cfg(unix)]
        {
            use std::os::unix::fs::DirBuilderExt;
            fs::DirBuilder::new().mode(0o700).create(path)
        }
        #[cfg(not(unix))]
        {
            fs::create_dir(path)
        }
    };
    match created {
        Ok(()) => {}
        Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => {
            existing_directory(path)?
        }
        Err(error) => return Err(error.into()),
    }
    // A synced child alone does not make its new entry in the parent durable.
    sync_directory(parent)
}
pub(crate) fn existing_directory(path: &Path) -> Result<(), Failure> {
    let metadata = fs::symlink_metadata(path)?;
    if !metadata.is_dir() || metadata.is_symlink() {
        return Err(Failure::new(ErrorCode::InvalidStoredData));
    }
    Ok(())
}

/// Identifies the private layout left by a generation write before publication.
/// The directory and its bytes remain available for manual inspection.
pub(crate) fn is_generation_stage(entry: &fs::DirEntry) -> Result<bool, Failure> {
    let name = entry.file_name();
    if !name
        .to_str()
        .is_some_and(|name| generation_stage_name(name, GENERATION_STAGE_PREFIX))
    {
        return Ok(false);
    }

    let directory = entry.path();
    existing_directory(&directory)?;
    #[cfg(windows)]
    reject_reparse_point(&fs::symlink_metadata(&directory)?)?;
    let mut database_name = None::<String>;
    let mut has_main = false;
    for child in fs::read_dir(directory)? {
        let child = child?;
        let Ok(name) = child.file_name().into_string() else {
            return Ok(false);
        };
        let base = strip_sidecar_suffix(&name);
        if !generation_stage_name(base, GENERATION_STAGE_DATABASE_PREFIX)
            || database_name
                .as_deref()
                .is_some_and(|expected| expected != base)
        {
            return Ok(false);
        }
        drop(open_regular(&child.path())?);
        database_name.get_or_insert_with(|| base.to_owned());
        has_main |= name == base;
    }
    Ok(database_name.is_none() || has_main)
}

fn generation_stage_name(name: &str, prefix: &str) -> bool {
    name.strip_prefix(prefix).is_some_and(|suffix| {
        suffix.len() == GENERATION_STAGE_RANDOM_LENGTH
            && suffix.bytes().all(|byte| byte.is_ascii_alphanumeric())
    })
}

/// An absent backup selector may only refer to the original fixed-name layout.
pub(crate) fn legacy_backup_only(directory: &Path) -> Result<bool, Failure> {
    for entry in fs::read_dir(directory)? {
        let entry = entry?;
        if !legacy_backup_layout_member(&entry, &entry.file_name())? {
            return Ok(false);
        }
    }
    Ok(true)
}

fn legacy_backup_layout_member(entry: &fs::DirEntry, name: &OsStr) -> Result<bool, Failure> {
    if name
        .to_str()
        .is_some_and(|name| strip_sidecar_suffix(name) == LEGACY_BACKUP_FILE)
    {
        return Ok(true);
    }
    is_desktop_metadata(entry, name)
}

fn is_desktop_metadata(entry: &fs::DirEntry, name: &OsStr) -> Result<bool, Failure> {
    // Finder and Explorer can add metadata without changing which checkpoint
    // the legacy directory selects. Leave these ordinary files untouched.
    let desktop_metadata = name.to_str().is_some_and(|name| {
        [".DS_Store", "desktop.ini", "Thumbs.db"]
            .into_iter()
            .any(|metadata| name.eq_ignore_ascii_case(metadata))
    });
    Ok(desktop_metadata && entry.file_type()?.is_file())
}
fn strip_sidecar_suffix(name: &str) -> &str {
    SIDECAR_SUFFIXES
        .into_iter()
        .find_map(|suffix| name.strip_suffix(suffix))
        .unwrap_or(name)
}

fn sidecar_paths(path: &Path) -> impl Iterator<Item = PathBuf> {
    SIDECAR_SUFFIXES
        .into_iter()
        .map(move |suffix| family_member(path, suffix))
}

fn family_paths(path: &Path) -> impl Iterator<Item = PathBuf> {
    std::iter::once(family_member(path, "")).chain(sidecar_paths(path))
}

pub(crate) fn has_sidecars(path: &Path) -> Result<bool, Failure> {
    for member in sidecar_paths(path) {
        if exists(&member)? {
            return Ok(true);
        }
    }
    Ok(false)
}

pub(crate) fn family_member(path: &Path, suffix: &str) -> PathBuf {
    let mut name = path.file_name().unwrap_or_default().to_os_string();
    name.push(suffix);
    path.with_file_name(name)
}
pub(crate) fn small_file(path: &Path) -> Result<Vec<u8>, Failure> {
    let mut bytes = Vec::new();
    open_regular(path)?
        .take((SMALL_FILE_LIMIT + 1) as u64)
        .read_to_end(&mut bytes)?;
    if bytes.len() > SMALL_FILE_LIMIT {
        return Err(Failure::new(ErrorCode::InvalidStoredData));
    }
    Ok(bytes)
}

/// A missing marker is distinct from a present but unreadable or invalid marker.
pub(crate) fn read_selector<T>(
    path: &Path,
    project: impl FnOnce(&str) -> T,
) -> Result<Option<T>, Failure> {
    if !exists(path)? {
        return Ok(None);
    }
    let bytes = small_file(path)?;
    let id = selector_id(&bytes).ok_or_else(|| Failure::new(ErrorCode::InvalidStoredData))?;
    Ok(Some(project(id)))
}
pub(crate) struct StoreLock(File);

impl Drop for StoreLock {
    fn drop(&mut self) {
        // Release the lock even if a concurrent process spawn still holds an
        // inherited descriptor until exec.
        let _ = self.0.unlock();
    }
}

pub(crate) fn lock(root: &Path) -> Result<StoreLock, Failure> {
    open_lock(root, true)
}
pub(crate) fn existing_lock(root: &Path) -> Result<StoreLock, Failure> {
    open_lock(root, false)
}
fn open_lock(root: &Path, create: bool) -> Result<StoreLock, Failure> {
    let path = root.join("store.lock");
    let existed = exists(&path)?;
    if existed {
        regular(&path)?;
    } else if !create {
        return Err(Failure::new(ErrorCode::InvalidStoredData));
    }
    let mut options = OpenOptions::new();
    options
        .read(true)
        .write(true)
        .create(create)
        .truncate(false);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.mode(0o600);
    }
    no_follow(&mut options);
    let file = match options.open(&path) {
        Err(error)
            if cfg!(target_os = "macos")
                && existed
                && matches!(
                    error.kind(),
                    std::io::ErrorKind::PermissionDenied | std::io::ErrorKind::ReadOnlyFilesystem
                ) =>
        {
            // Locking does not change the file's contents. Do not create or
            // follow a replacement, or weaken the exclusive lock below.
            open_regular(&path)?
        }
        result => {
            let file = result?;
            validate_regular_handle(&file, Failure::from)?;
            file
        }
    };
    file.try_lock().map_err(|error| match error {
        std::fs::TryLockError::WouldBlock => Failure::new(ErrorCode::Busy),
        std::fs::TryLockError::Error(_) => Failure::new(ErrorCode::IoFailure),
    })?;
    Ok(StoreLock(file))
}
pub(crate) fn staged_file(path: &Path, bytes: &[u8]) -> Result<tempfile::NamedTempFile, Failure> {
    let parent = path
        .parent()
        .ok_or_else(|| Failure::new(ErrorCode::InvalidConfiguration))?;
    stage_parts(parent, &tempfile::Builder::new(), &[bytes])
}

pub(crate) fn stage_parts(
    parent: &Path,
    builder: &tempfile::Builder<'_, '_>,
    parts: &[&[u8]],
) -> Result<tempfile::NamedTempFile, Failure> {
    // Replacements retain file attributes on Windows; staging must use normal files.
    let mut file = builder.make_in(parent, private_new_file)?;
    for part in parts {
        file.write_all(part)?;
    }
    file.as_file().sync_all()?;
    Ok(file)
}
pub(crate) fn publish_new(path: &Path, bytes: &[u8]) -> Result<(), Failure> {
    let staged = staged_file(path, bytes)?.into_temp_path();
    persist_new(staged, path)?;
    sync_directory(
        path.parent()
            .ok_or_else(|| Failure::new(ErrorCode::InvalidConfiguration))?,
    )
}
/// Publishes a staged file without replacing an existing entry. The caller
/// syncs the destination directory after publication.
pub(crate) fn persist_new(source: tempfile::TempPath, destination: &Path) -> std::io::Result<()> {
    #[cfg(not(windows))]
    {
        source
            .persist_noclobber(destination)
            .map_err(|error| error.error)
    }
    #[cfg(windows)]
    {
        let mut source = source;
        move_file(&source, destination, false)?;
        // After the move the old name can be reused by another writer.
        source.disable_cleanup(true);
        Ok(())
    }
}
pub(crate) fn atomic_replace(source: &Path, destination: &Path) -> Result<(), Failure> {
    if exists(destination)? {
        regular(destination)?;
    }
    #[cfg(not(windows))]
    fs::rename(source, destination)?;
    #[cfg(windows)]
    move_file(source, destination, true)?;
    sync_directory(
        destination
            .parent()
            .ok_or_else(|| Failure::new(ErrorCode::InvalidConfiguration))?,
    )
}
#[cfg(windows)]
fn move_file(source: &Path, destination: &Path, replace: bool) -> std::io::Result<()> {
    use std::os::windows::ffi::OsStrExt;
    use windows_sys::Win32::Storage::FileSystem::{
        MOVEFILE_REPLACE_EXISTING, MOVEFILE_WRITE_THROUGH, MoveFileExW,
    };
    let source: Vec<u16> = source.as_os_str().encode_wide().chain(Some(0)).collect();
    let destination: Vec<u16> = destination
        .as_os_str()
        .encode_wide()
        .chain(Some(0))
        .collect();
    let flags = MOVEFILE_WRITE_THROUGH
        | if replace {
            MOVEFILE_REPLACE_EXISTING
        } else {
            0
        };
    if unsafe { MoveFileExW(source.as_ptr(), destination.as_ptr(), flags) } == 0 {
        return Err(std::io::Error::last_os_error());
    }
    Ok(())
}
pub(crate) fn sync_directory(path: &Path) -> Result<(), Failure> {
    #[cfg(unix)]
    File::open(path)?.sync_all()?;
    #[cfg(not(unix))]
    let _ = path;
    Ok(())
}
/// Modification dates are metadata, not an integrity condition. Preserve signed
/// Unix seconds for valid files written before the epoch, including fractions.
pub(crate) fn modification_time(metadata: &fs::Metadata) -> Result<f64, Failure> {
    Ok(match metadata.modified()?.duration_since(UNIX_EPOCH) {
        Ok(duration) => duration.as_secs_f64(),
        Err(error) => -error.duration().as_secs_f64(),
    })
}
pub(crate) fn preserve_family(path: &Path, root: &Path) -> Result<PathBuf, Failure> {
    let expected = family_fingerprint(path)?;
    let parent = root.join("Recovery");
    directory(&parent)?;
    let destination = parent.join(digest_hex(expected));
    if exists(&destination)? {
        existing_directory(&destination)?;
        require_family_fingerprint(
            &destination.join(path.file_name().unwrap()),
            expected,
            ErrorCode::InvalidStoredData,
        )?;
        require_family_revision(path, expected)?;
        // Finish publication durability even after an earlier process stopped
        // between renaming a complete capture and syncing its parent.
        sync_directory(&parent)?;
        sync_directory(root)?;
        return Ok(destination);
    }
    let staging = tempfile::Builder::new()
        .prefix(".capture-")
        .tempdir_in(&parent)?;
    let result = staging.path();
    copy_family_into(path, result, true)?;
    sync_directory(result)?;
    require_family_fingerprint(
        &result.join(path.file_name().unwrap()),
        expected,
        ErrorCode::Busy,
    )?;
    require_family_revision(path, expected)?;
    if exists(&destination)? {
        existing_directory(&destination)?;
        if family_fingerprint(&destination.join(path.file_name().unwrap()))? != expected {
            return Err(Failure::new(ErrorCode::InvalidStoredData));
        }
    } else {
        fs::rename(result, &destination)?;
    }
    sync_directory(&parent)?;
    sync_directory(root)?;
    Ok(destination)
}

/// Refuse oversized or non-regular managed members before SQLite sees them.
#[cfg(feature = "legacy-sqlite")]
pub(crate) fn check_raw_family_size(path: &Path) -> Result<(), Failure> {
    let mut remaining = MAXIMUM_RAW_RECOVERY_BYTES;
    for member in family_paths(path) {
        match fs::symlink_metadata(member) {
            Ok(metadata) if metadata.is_file() => {
                consume_raw_bytes(&mut remaining, metadata.len())?
            }
            Ok(_) => return Err(Failure::new(ErrorCode::InvalidStoredData)),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
            Err(error) => return Err(error.into()),
        }
    }
    Ok(())
}

fn require_family_fingerprint(
    path: &Path,
    expected: [u8; 32],
    invalid_copy: ErrorCode,
) -> Result<(), Failure> {
    if family_fingerprint(path)? != expected {
        return Err(Failure::new(invalid_copy));
    }
    Ok(())
}

pub(crate) fn require_family_revision(path: &Path, expected: [u8; 32]) -> Result<(), Failure> {
    require_family_fingerprint(path, expected, ErrorCode::Busy)
}

/// Copies bounded regular files and returns metadata from the copied main-file handle.
pub(crate) fn copy_family_into(
    path: &Path,
    directory: &Path,
    durable: bool,
) -> Result<Option<fs::Metadata>, Failure> {
    let mut remaining = MAXIMUM_RAW_RECOVERY_BYTES;
    let mut main = None;
    for source in family_paths(path) {
        let Some((input, metadata)) = open_bounded_source(&source, remaining)? else {
            continue;
        };
        if source == path {
            main = Some(metadata);
        }
        let mut input = input.take(remaining.saturating_add(1));
        let target = directory.join(source.file_name().unwrap());
        let mut output = private_new_file(&target)?;
        consume_raw_bytes(&mut remaining, std::io::copy(&mut input, &mut output)?)?;
        if durable {
            output.sync_all()?;
        }
    }
    Ok(main)
}

pub(crate) fn family_fingerprint(path: &Path) -> Result<[u8; 32], Failure> {
    let mut remaining = MAXIMUM_RAW_RECOVERY_BYTES;
    family_fingerprint_bounded(path, &mut remaining)
}

fn family_fingerprint_bounded(path: &Path, remaining: &mut u64) -> Result<[u8; 32], Failure> {
    let mut state = Sha256::new();
    state.update(b"configuration-storage-raw-family-v1\0");
    let name = path.file_name().unwrap_or_default().as_encoded_bytes();
    hash_length_prefixed(&mut state, name);
    hash_family(&mut state, path, remaining)?;
    Ok(state.finalize().into())
}

pub(crate) fn canonical_uuid(value: &str) -> bool {
    Uuid::parse_str(value)
        .is_ok_and(|id| id.hyphenated().encode_lower(&mut Uuid::encode_buffer()) == value)
}

fn selector_id(bytes: &[u8]) -> Option<&str> {
    std::str::from_utf8(bytes)
        .ok()
        .filter(|id| canonical_uuid(id))
}

fn is_managed_backup_member(name: &str, layout: Layout) -> bool {
    let name = strip_sidecar_suffix(name);
    (layout == Layout::Legacy && name == LEGACY_BACKUP_FILE)
        || layout.snapshot_stem(name).is_some_and(canonical_uuid)
}

/// Bind the selector and the selected family. If selection is ambiguous,
/// bind only managed backup members, including orphaned sidecars.
#[derive(PartialEq, Eq)]
pub(crate) struct BackupFingerprint {
    pub digest: [u8; 32],
    pub selection: BackupSelection,
}

#[derive(PartialEq, Eq)]
pub(crate) enum BackupSelection {
    Checkpoint(String),
    DamagedMarker([u8; 32]),
    Unselected,
}

pub(crate) fn backup_fingerprint_at(
    root: &Path,
    reservation: Option<&OsStr>,
    layout: Layout,
) -> Result<BackupFingerprint, Failure> {
    const MAXIMUM_MANAGED_MEMBERS: usize = 1024;
    let mut state = Sha256::new();
    state.update(match layout {
        Layout::Legacy => b"configuration-storage-backup-files-v2\0".as_slice(),
        Layout::Native => b"configuration-storage-native-backup-v1\0".as_slice(),
    });
    let mut remaining = MAXIMUM_RAW_RECOVERY_BYTES;
    let marker = hash_file_bounded(
        &mut state,
        &root.join(layout.active_backup()),
        SMALL_FILE_LIMIT + 1,
        &mut remaining,
    )?;
    let directory = root.join(layout.backups());
    let exists = exists(&directory)?;
    if exists {
        existing_directory(&directory)?;
    }
    let selection = if let Some((name, marker)) = marker
        .as_ref()
        .and_then(|marker| selector_id(&marker.prefix).map(|name| (name, marker)))
    {
        state.update([1]);
        let name = layout.snapshot_filename(name);
        let path = directory.join(&name);
        let present = hash_family(&mut state, &path, &mut remaining)?;
        if present {
            BackupSelection::Checkpoint(name)
        } else {
            BackupSelection::DamagedMarker(marker.digest)
        }
    } else {
        state.update([0]);
        let mut names = BTreeSet::new();
        let mut legacy_only = layout == Layout::Legacy;
        if exists {
            for entry in fs::read_dir(&directory)? {
                let entry = entry?;
                let name = entry.file_name();
                // An owned publication candidate is checked separately before selection.
                if reservation == Some(name.as_os_str()) {
                    continue;
                }
                legacy_only = legacy_only && legacy_backup_layout_member(&entry, &name)?;
                if name
                    .to_str()
                    .is_some_and(|name| is_managed_backup_member(name, layout))
                {
                    names.insert(name);
                    if names.len() > MAXIMUM_MANAGED_MEMBERS {
                        return Err(Failure::new(ErrorCode::RawRecoveryLimitExceeded));
                    }
                }
            }
        }
        for name in &names {
            hash_length_prefixed(&mut state, name.as_encoded_bytes());
            hash_file_bounded(&mut state, &directory.join(name), 0, &mut remaining)?;
        }
        if let Some(marker) = marker {
            BackupSelection::DamagedMarker(marker.digest)
        } else if legacy_only && names.contains(OsStr::new(LEGACY_BACKUP_FILE)) {
            BackupSelection::Checkpoint(LEGACY_BACKUP_FILE.into())
        } else {
            BackupSelection::Unselected
        }
    };
    Ok(BackupFingerprint {
        digest: state.finalize().into(),
        selection,
    })
}

pub(crate) fn validate_captured_selector(
    path: &Path,
    expected: [u8; 32],
    changed: ErrorCode,
) -> Result<(), Failure> {
    if file_digest(path)? != Some(expected) {
        return Err(Failure::new(changed));
    }
    Ok(())
}

pub(crate) fn file_digest(path: &Path) -> Result<Option<[u8; 32]>, Failure> {
    let mut remaining = MAXIMUM_RAW_RECOVERY_BYTES;
    Ok(hash_file_bounded(&mut Sha256::new(), path, 0, &mut remaining)?.map(|file| file.digest))
}

pub(crate) fn require_staged_file(path: &Path, changed: ErrorCode) -> Result<(), Failure> {
    open_bounded_source(path, MAXIMUM_RAW_RECOVERY_BYTES)?
        .map(|_| ())
        .ok_or_else(|| Failure::new(changed))
}

#[derive(PartialEq, Eq)]
pub(crate) struct SelectionFingerprint {
    pub digest: [u8; 32],
    pub selector_digest: Option<[u8; 32]>,
    pub family_digest: Option<[u8; 32]>,
}

/// Hashes bytes without opening SQLite, including corrupt files and explicit absence.
/// Only a canonical marker can select paths; malformed marker bytes are still bound.
pub(crate) fn selection_fingerprint_at(
    root: &Path,
    layout: Layout,
) -> Result<SelectionFingerprint, Failure> {
    let mut state = Sha256::new();
    state.update(match layout {
        Layout::Legacy => b"configuration-storage-selection-v1".as_slice(),
        Layout::Native => b"configuration-storage-native-selection-v1".as_slice(),
    });
    let mut remaining = MAXIMUM_RAW_RECOVERY_BYTES;
    let marker = hash_file_bounded(
        &mut state,
        &root.join(layout.active_generation()),
        SMALL_FILE_LIMIT + 1,
        &mut remaining,
    )?;
    let family_digest = if let Some(name) = marker
        .as_ref()
        .and_then(|marker| selector_id(&marker.prefix))
    {
        state.update([1]);
        let directory = root.join(layout.generations());
        if exists(&directory)? {
            existing_directory(&directory)?;
        }
        let selected = directory.join(layout.snapshot_filename(name));
        let digest = family_fingerprint_bounded(&selected, &mut remaining)?;
        state.update(digest);
        Some(digest)
    } else {
        state.update([0]);
        None
    };
    Ok(SelectionFingerprint {
        digest: state.finalize().into(),
        selector_digest: marker.map(|marker| marker.digest),
        family_digest,
    })
}

/// Open an observed source without following links and reject an oversized member
/// before reading it. Loss after the presence check is a change to the source.
fn open_bounded_source(
    path: &Path,
    remaining: u64,
) -> Result<Option<(File, fs::Metadata)>, Failure> {
    if !exists(path)? {
        return Ok(None);
    }
    let file = open_regular_with(path, |error| {
        if error.kind() == std::io::ErrorKind::NotFound {
            Failure::new(ErrorCode::Busy)
        } else {
            error.into()
        }
    })?;
    let metadata = file.metadata()?;
    if metadata.len() > remaining {
        return Err(Failure::new(ErrorCode::RawRecoveryLimitExceeded));
    }
    Ok(Some((file, metadata)))
}

fn consume_raw_bytes(remaining: &mut u64, count: u64) -> Result<(), Failure> {
    *remaining = remaining
        .checked_sub(count)
        .ok_or_else(|| Failure::new(ErrorCode::RawRecoveryLimitExceeded))?;
    Ok(())
}

struct HashedFile {
    prefix: Vec<u8>,
    digest: [u8; 32],
}

/// Hash the main file followed by every sidecar, including markers of absence.
fn hash_family(state: &mut Sha256, path: &Path, remaining: &mut u64) -> Result<bool, Failure> {
    let main_present = hash_file_bounded(state, path, 0, remaining)?.is_some();
    for sidecar in sidecar_paths(path) {
        hash_file_bounded(state, &sidecar, 0, remaining)?;
    }
    Ok(main_present)
}

fn hash_file_bounded(
    state: &mut Sha256,
    path: &Path,
    prefix_limit: usize,
    remaining: &mut u64,
) -> Result<Option<HashedFile>, Failure> {
    let Some((mut file, _)) = open_bounded_source(path, *remaining)? else {
        state.update([0]);
        return Ok(None);
    };
    state.update([1]);
    let mut digest = Sha256::new();
    let mut prefix = Vec::new();
    let mut buffer = [0; 64 * 1024];
    loop {
        let capacity = remaining.saturating_add(1).min(buffer.len() as u64) as usize;
        let count = file.read(&mut buffer[..capacity])?;
        if count == 0 {
            break;
        }
        consume_raw_bytes(remaining, count as u64)?;
        digest.update(&buffer[..count]);
        let retain = count.min(prefix_limit - prefix.len());
        prefix.extend_from_slice(&buffer[..retain]);
    }
    let digest = digest.finalize().into();
    state.update(digest);
    Ok(Some(HashedFile { prefix, digest }))
}

#[cfg(all(test, unix))]
#[test]
fn releasing_store_lock_does_not_wait_for_a_duplicated_descriptor() {
    let directory = tempfile::tempdir().unwrap();
    let lease = lock(directory.path()).unwrap();
    let inherited = lease.0.try_clone().unwrap();
    assert!(matches!(
        existing_lock(directory.path()),
        Err(Failure {
            code: ErrorCode::Busy,
            ..
        })
    ));

    drop(lease);
    let next = existing_lock(directory.path()).unwrap();
    drop(inherited);
    assert!(matches!(
        existing_lock(directory.path()),
        Err(Failure {
            code: ErrorCode::Busy,
            ..
        })
    ));
    drop(next);
}
