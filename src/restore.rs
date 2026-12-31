use crate::{
    ErrorKind, Generation, Result, Snapshot, Store,
    backup::BackupRevision,
    files::{self, Layout, SelectionFingerprint},
    publish::{Publication, Source},
};
use std::{fmt, path::PathBuf, time::SystemTime};

/// Verified bytes that [`Store::restore`] can make current.
///
/// Check [`Review::payload`] against the application's schema first, and ask the user if the
/// restore discards something. The review expires when the files it was based on change.
pub struct Review {
    root: PathBuf,
    owner: String,
    payload: Vec<u8>,
    generation: Option<Generation>,
    modified_at: Option<SystemTime>,
    basis: Basis,
}

enum Basis {
    Primary(Layout, SelectionFingerprint),
    Backup(BackupRevision),
}

impl Review {
    /// The exact bytes to restore.
    pub fn payload(&self) -> &[u8] {
        &self.payload
    }

    /// The generation the bytes were saved as, unless they came from the caller.
    pub fn generation(&self) -> Option<&Generation> {
        self.generation.as_ref()
    }

    /// When the reviewed file was last written, unless the bytes came from the caller.
    pub fn modified_at(&self) -> Option<SystemTime> {
        self.modified_at
    }
}

impl fmt::Debug for Review {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Review")
            .field("generation", &self.generation)
            .field("modified_at", &self.modified_at)
            .field("payload_bytes", &self.payload.len())
            .finish_non_exhaustive()
    }
}

impl Store {
    /// Read the backup for a restore. This works even if the current payload is damaged.
    pub fn review_backup(&self) -> Result<Review> {
        let (_lock, _) = self.lock()?;
        let (snapshot, modified_at, revision) = self.read_backup()?;
        Ok(self.review(snapshot, modified_at, Basis::Backup(revision)))
    }

    /// Read a listed snapshot for a restore.
    ///
    /// Pass the generation shown to the user as `expected` to get [`ErrorKind::Changed`] if the
    /// file has changed since.
    pub fn review_snapshot(&self, id: &str, expected: Option<&Generation>) -> Result<Review> {
        let (_lock, layout) = self.lock()?;
        let (record, modified_at) = self.read_retained(layout, id)?;
        if expected.is_some_and(|expected| *expected != record.generation) {
            return Err(ErrorKind::Changed.into());
        }
        let basis = self.primary_basis(layout)?;
        Ok(self.review(record.into_snapshot(), modified_at, basis))
    }

    /// Prepare to restore bytes from elsewhere, such as a [`RecoveryCopy`](crate::RecoveryCopy)
    /// or an unsaved draft.
    pub fn review_payload(&self, payload: impl Into<Vec<u8>>) -> Result<Review> {
        let payload = payload.into();
        self.check_payload_size(&payload)?;
        let (_lock, layout) = self.lock()?;
        Ok(Review {
            root: self.options.directory.clone(),
            owner: self.options.owner.clone(),
            payload,
            generation: None,
            modified_at: None,
            basis: self.primary_basis(layout)?,
        })
    }

    fn review(&self, snapshot: Snapshot, modified_at: SystemTime, basis: Basis) -> Review {
        Review {
            root: self.options.directory.clone(),
            owner: self.options.owner.clone(),
            payload: snapshot.payload,
            generation: Some(snapshot.generation),
            modified_at: Some(modified_at),
            basis,
        }
    }

    fn primary_basis(&self, layout: Layout) -> Result<Basis> {
        let fingerprint = files::selection_fingerprint_at(self.root(), layout)?;
        Ok(Basis::Primary(layout, fingerprint))
    }

    /// Make the reviewed bytes current and return their new generation.
    ///
    /// The previous file stays available through [`Store::snapshots`]. Fails with
    /// [`ErrorKind::Changed`] if the current data, or the reviewed backup, changed in the
    /// meantime. A legacy store becomes a native one.
    pub fn restore(&self, review: &Review) -> Result<Generation> {
        if review.root != self.options.directory || review.owner != self.options.owner {
            return Err(ErrorKind::Changed.into());
        }
        self.check_payload_size(&review.payload)?;
        let (_lock, _) = self.lock()?;
        let (layout, primary) = match &review.basis {
            Basis::Primary(layout, fingerprint) => (*layout, fingerprint),
            Basis::Backup(revision) => (revision.primary_layout, &revision.primary),
        };
        let validate = || match &review.basis {
            Basis::Backup(revision) => self.require_backup_revision(revision, None),
            Basis::Primary(layout, fingerprint) => {
                if self.layout()? != *layout
                    || files::selection_fingerprint_at(self.root(), *layout)? != *fingerprint
                {
                    return Err(ErrorKind::Changed.into());
                }
                Ok(())
            }
        };
        validate()?;
        #[cfg(test)]
        crate::tests::phase(crate::tests::Phase::RestoreAdmitted);
        let publication = match primary.selector_digest {
            Some(digest) => {
                self.preserve_selector(layout.active_generation(), digest)?;
                Publication::Replace
            }
            None => Publication::Create,
        };
        self.publish_generation(
            layout,
            Source::New(&review.payload),
            publication,
            ErrorKind::Changed,
            |_| validate(),
        )
    }

    /// Copy a selector before replacing it. The snapshots alone cannot tell which one it named.
    pub(crate) fn preserve_selector(&self, name: &str, digest: [u8; 32]) -> Result<()> {
        let selector = self.root().join(name);
        if !files::exists(&selector)? {
            return Err(ErrorKind::Changed.into());
        }
        let captured = files::preserve_family(&selector, self.root())?;
        #[cfg(test)]
        crate::tests::phase(crate::tests::Phase::SelectorCaptured);
        if files::file_digest(&captured.join(name))? != Some(digest) {
            return Err(ErrorKind::Changed.into());
        }
        Ok(())
    }
}
