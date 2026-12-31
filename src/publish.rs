//! Publication of new files. A file becomes current only when its selector is renamed into place.

use crate::{
    Error, ErrorKind, Generation, Result, Store,
    files::{self, Layout},
    format,
    snapshot::Record,
    store::OWNER_MARKER,
};
use sha2::{Digest, Sha256};
use std::{ffi::OsStr, fs, path::Path};
use tempfile::TempPath;
use uuid::Uuid;

pub(crate) enum Publication {
    Create,
    Replace,
}

pub(crate) enum Source<'a> {
    New(&'a [u8]),
    Preserve(&'a Record),
}

pub(crate) struct Staged {
    pub(crate) path: TempPath,
    pub(crate) digest: [u8; 32],
}

impl Store {
    pub(crate) fn publish_generation(
        &self,
        source_layout: Layout,
        source: Source<'_>,
        publication: Publication,
        changed: ErrorKind,
        validate: impl Fn(Option<&OsStr>) -> Result<()>,
    ) -> Result<Generation> {
        let layout = Layout::Native;
        let directory = self.root().join(layout.generations());
        let selector = self.root().join(layout.active_generation());
        files::directory(&directory)?;
        let staging = tempfile::Builder::new()
            .prefix(files::GENERATION_STAGE_PREFIX)
            .rand_bytes(files::GENERATION_STAGE_RANDOM_LENGTH)
            .tempdir_in(&directory)?;
        let mut digest = Sha256::new();
        let (path, generation) = match source {
            Source::New(payload) => {
                format::stage_new(staging.path(), &self.options, payload, Some(&mut digest))?
            }
            Source::Preserve(record) => (
                format::stage_copy(staging.path(), &self.options, record, Some(&mut digest))?,
                record.generation.clone(),
            ),
        };
        let staged = Staged {
            path,
            digest: digest.finalize().into(),
        };
        publish_snapshot(
            staged,
            &directory,
            &selector,
            changed,
            |reserved| {
                drop(staging);
                #[cfg(test)]
                crate::tests::phase(crate::tests::Phase::FreshGenerationStaged);
                if self.layout()? != source_layout {
                    return Err(changed.into());
                }
                validate(Some(reserved))?;
                // An interrupted upgrade may have left a native selector that never took effect.
                if source_layout == Layout::Legacy && files::exists(&selector)? {
                    return Ok(Publication::Replace);
                }
                Ok(publication)
            },
            |candidate, digest| {
                if source_layout == Layout::Legacy {
                    self.publish_native_owner(candidate, digest, changed, || validate(None))?;
                }
                Ok(generation)
            },
        )
    }

    /// Switch the store to the native layout. Until this rename even a complete native snapshot
    /// is inactive.
    fn publish_native_owner(
        &self,
        candidate: &Path,
        digest: [u8; 32],
        changed: ErrorKind,
        validate: impl FnOnce() -> Result<()>,
    ) -> Result<()> {
        #[cfg(test)]
        crate::tests::phase(crate::tests::Phase::BeforeNativeOwnerPublication);
        let layout = Layout::Native;
        let marker = self.root().join(OWNER_MARKER);
        let owner = files::staged_file(&marker, self.native_owner().as_bytes())?.into_temp_path();
        if self.layout()? != Layout::Legacy {
            return Err(changed.into());
        }
        validate()?;
        let selector = self.root().join(layout.active_generation());
        let selected = files::read_selector(&selector, |id| {
            self.root()
                .join(layout.generations())
                .join(layout.snapshot_filename(id))
        })?;
        if selected.as_deref() != Some(candidate) || !is_intact(candidate, digest)? {
            return Err(changed.into());
        }
        files::atomic_replace(&owner, &marker)
    }
}

/// Move a staged snapshot to a fresh name and select it. `validate` runs with the new file in
/// place, and the file is checked again right before selection.
pub(crate) fn publish_snapshot<T>(
    staged: Staged,
    directory: &Path,
    selector: &Path,
    changed: ErrorKind,
    validate: impl FnOnce(&OsStr) -> Result<Publication>,
    finish: impl FnOnce(&Path, [u8; 32]) -> Result<T>,
) -> Result<T> {
    let Staged { path, digest } = staged;
    files::require_staged_file(&path, changed)?;
    let id = Uuid::new_v4().to_string();
    let filename = Layout::Native.snapshot_filename(&id);
    let candidate = directory.join(&filename);
    let staged_selector = files::staged_file(selector, id.as_bytes())?.into_temp_path();
    files::persist_new(path, &candidate)?;
    let result = (|| {
        files::sync_directory(directory)?;
        let publication = validate(OsStr::new(&filename))?;
        if !is_intact(&candidate, digest)? {
            return Err(changed.into());
        }
        match publication {
            Publication::Create => {
                #[cfg(test)]
                crate::tests::phase(crate::tests::Phase::BeforeInitialSelectorPublication);
                persist_new_or(staged_selector, selector, changed)?;
                files::sync_directory(selector.parent().unwrap())?;
            }
            Publication::Replace => files::atomic_replace(&staged_selector, selector)?,
        }
        finish(&candidate, digest)
    })();
    if result.is_err() {
        discard_unselected(selector, &id, &candidate, digest);
    }
    result
}

pub(crate) fn is_intact(path: &Path, digest: [u8; 32]) -> Result<bool> {
    Ok(files::file_digest(path)? == Some(digest) && !files::has_sidecars(path)?)
}

pub(crate) fn persist_new_or(
    source: TempPath,
    destination: &Path,
    exists: ErrorKind,
) -> Result<()> {
    files::persist_new(source, destination).map_err(|error| {
        if error.kind() == std::io::ErrorKind::AlreadyExists {
            Error::with_source(exists, error)
        } else {
            error.into()
        }
    })
}

/// Remove a failed candidate. A sync error can follow publication, so keep the file whenever it
/// may be selected or no longer holds the bytes written here.
fn discard_unselected(selector: &Path, id: &str, path: &Path, digest: [u8; 32]) {
    let unselected = match files::exists(selector) {
        Ok(false) => true,
        Ok(true) => match files::small_file(selector) {
            Ok(bytes) => bytes != id.as_bytes(),
            // Not a small regular file, so not the selector written here.
            Err(error) => error.kind() == ErrorKind::Damaged,
        },
        Err(_) => false,
    };
    if unselected && is_intact(path, digest).unwrap_or(false) {
        let _ = fs::remove_file(path);
        let _ = files::sync_directory(path.parent().unwrap());
    }
}
