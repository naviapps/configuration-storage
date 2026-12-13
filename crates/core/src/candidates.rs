//! Explicit bounded inspection of managed snapshot files; never chooses a recovery policy.
use crate::{
    ConfigurationStore, ErrorCode, Failure, MAXIMUM_CANDIDATES_PER_PAGE, PreparedSnapshotRestore,
    Snapshot, SnapshotCandidate, SnapshotCandidatePage, SnapshotCandidateReference,
    SnapshotCandidateSource, SnapshotSummary, SnapshotSummaryPage, database,
    filesystem::{
        self, ACTIVE_BACKUP, ACTIVE_GENERATION, BACKUPS, GENERATIONS, LEGACY_BACKUP_FILE,
    },
};
use std::{collections::BTreeMap, fs, path::Path};
const BACKUP_PREFIX: &str = "backup:";
const LEGACY_BACKUP: &str = "snapshot";

impl SnapshotCandidateSource {
    fn directory(self) -> &'static str {
        match self {
            Self::Generation => GENERATIONS,
            Self::Backup => BACKUPS,
        }
    }

    fn selector(self) -> &'static str {
        match self {
            Self::Generation => ACTIVE_GENERATION,
            Self::Backup => ACTIVE_BACKUP,
        }
    }

    fn prefix(self) -> &'static str {
        match self {
            Self::Generation => "",
            Self::Backup => BACKUP_PREFIX,
        }
    }

    fn id(self, stem: &str) -> String {
        [self.prefix(), stem].concat()
    }

    fn accepts(self, stem: &str) -> bool {
        filesystem::canonical_uuid(stem) || (self == Self::Backup && stem == LEGACY_BACKUP)
    }
}

fn parse_id(id: &str) -> Option<(SnapshotCandidateSource, &str)> {
    let (source, stem) = match id.strip_prefix(BACKUP_PREFIX) {
        Some(stem) => (SnapshotCandidateSource::Backup, stem),
        None => (SnapshotCandidateSource::Generation, id),
    };
    source.accepts(stem).then_some((source, stem))
}

fn source_failure(path: &Path, expected: Option<[u8; 32]>, error: Failure) -> Failure {
    if matches!(error.code, ErrorCode::IoFailure | ErrorCode::Busy) {
        if matches!(filesystem::exists(path), Ok(false)) {
            return Failure::new(ErrorCode::SnapshotCandidateMissing);
        }
        if error.code == ErrorCode::IoFailure
            && let Some(expected) = expected
            && filesystem::family_fingerprint(path).is_ok_and(|current| current != expected)
        {
            return Failure::new(ErrorCode::Busy);
        }
    }
    error
}

impl ConfigurationStore {
    /// Selection is advisory for read-only candidates. A failed lookup must
    /// not prevent listing or reading independently verifiable data.
    fn candidate_selection(&self, source: SnapshotCandidateSource) -> Option<String> {
        self.read_candidate_selection(source).ok().flatten()
    }

    /// Only used for candidate metadata, never to authorize a write or restore.
    fn read_candidate_selection(
        &self,
        source: SnapshotCandidateSource,
    ) -> Result<Option<String>, Failure> {
        let marker = self.root().join(source.selector());
        let selected = filesystem::read_selector(&marker, |stem| source.id(stem))?;
        if selected.is_none() && source == SnapshotCandidateSource::Backup {
            let directory = self.root().join(BACKUPS);
            if filesystem::exists(&directory.join(LEGACY_BACKUP_FILE))?
                && filesystem::legacy_backup_only(&directory)?
            {
                return Ok(Some(source.id(LEGACY_BACKUP)));
            }
        }
        Ok(selected)
    }

    /// Lists unverified references, not per-save history or restore authorization.
    /// None scans both sources. A scoped query requires a cursor from that source.
    /// Calls are individually locked. Restart paging to rescan concurrent file changes.
    pub fn list_snapshot_candidates(
        &self,
        limit: usize,
        after: Option<&str>,
        source: Option<SnapshotCandidateSource>,
    ) -> Result<SnapshotCandidatePage, Failure> {
        if !(1..=MAXIMUM_CANDIDATES_PER_PAGE).contains(&limit)
            || after.is_some_and(|value| {
                parse_id(value).is_none_or(|(cursor_source, _)| {
                    source.is_some_and(|requested| requested != cursor_source)
                })
            })
        {
            return Err(Failure::new(ErrorCode::InvalidConfiguration));
        }
        let _lease = self.lock()?;
        let mut ids = BTreeMap::<String, _>::new();
        let all_sources = [
            SnapshotCandidateSource::Generation,
            SnapshotCandidateSource::Backup,
        ];
        let sources = if source.is_some() {
            source.as_slice()
        } else {
            &all_sources
        };
        for &source in sources {
            let directory = self.root().join(source.directory());
            if !filesystem::exists(&directory)? {
                continue;
            }
            filesystem::existing_directory(&directory)?;
            for entry in fs::read_dir(&directory)? {
                let entry = entry?;
                let kind = entry.file_type()?;
                if !kind.is_file() || kind.is_symlink() {
                    continue;
                }
                let name = entry.file_name();
                let Some(stem) = name.to_str().and_then(|name| name.strip_suffix(".sqlite")) else {
                    continue;
                };
                if !source.accepts(stem) {
                    continue;
                }
                // Compare the complete wire ID without allocating for entries
                // before the cursor or beyond the bounded result.
                let key = || source.prefix().bytes().chain(stem.bytes());
                if after.is_some_and(|cursor| key().le(cursor.bytes()))
                    || (ids.len() > limit && key().ge(ids.last_key_value().unwrap().0.bytes()))
                {
                    continue;
                }
                ids.insert(source.id(stem), source);
                if ids.len() > limit + 1 {
                    ids.pop_last();
                }
            }
        }
        let more = ids.len() > limit;
        if more {
            ids.pop_last();
        }
        let next_cursor = more.then(|| ids.last_key_value().unwrap().0.clone());
        let mut generations = None;
        let mut backups = None;
        let mut candidates = Vec::with_capacity(ids.len());
        for (id, source) in ids {
            let selection = match source {
                SnapshotCandidateSource::Generation => &mut generations,
                SnapshotCandidateSource::Backup => &mut backups,
            };
            if selection.is_none() {
                *selection = Some(self.candidate_selection(source));
            }
            candidates.push(SnapshotCandidateReference {
                is_selected: selection
                    .as_ref()
                    .unwrap()
                    .as_ref()
                    .map(|selected| selected == &id),
                id,
                source,
            });
        }
        Ok(SnapshotCandidatePage {
            candidates,
            next_cursor,
        })
    }

    /// Inspect one bounded page, dropping the payload bytes after each callback.
    /// Missing, unreadable, uninitialized and rejected candidates set `skipped`.
    /// The cursor advances across all references, even if none pass inspection.
    /// Re-read any chosen candidate before presenting or approving a restore.
    pub fn summarize_snapshot_candidates<T>(
        &self,
        limit: usize,
        after: Option<&str>,
        source: Option<SnapshotCandidateSource>,
        mut summarize: impl FnMut(&[u8]) -> Option<T>,
    ) -> Result<SnapshotSummaryPage<T>, Failure> {
        let page = self.list_snapshot_candidates(limit, after, source)?;
        let entries: Vec<_> = page
            .candidates
            .iter()
            .filter_map(|reference| {
                let candidate = self.read_snapshot_candidate(&reference.id).ok()?;
                Some(SnapshotSummary {
                    id: candidate.id,
                    generation: candidate.snapshot.generation?,
                    modified_at: candidate.modified_at,
                    summary: summarize(candidate.snapshot.payload.as_deref()?)?,
                })
            })
            .collect();
        Ok(SnapshotSummaryPage {
            skipped: entries.len() != page.candidates.len(),
            entries,
            next_cursor: page.next_cursor,
        })
    }

    /// Reads immutable verified bytes from a private copy. Original main/journal/WAL/SHM
    /// files are never opened by SQLite, changed or removed by this inspection.
    pub fn read_snapshot_candidate(&self, id: &str) -> Result<SnapshotCandidate, Failure> {
        let (source, stem) =
            parse_id(id).ok_or_else(|| Failure::new(ErrorCode::InvalidConfiguration))?;
        let _lease = self.lock()?;
        let (snapshot, modified_at) = self.read_candidate_locked(source, stem)?;
        Ok(SnapshotCandidate {
            id: id.to_owned(),
            source,
            snapshot,
            modified_at,
            is_selected: self
                .candidate_selection(source)
                .as_ref()
                .map(|selected| selected == id),
        })
    }

    /// Rechecks a listed candidate and binds its original bytes to the current raw
    /// selection under one store lease. A mismatched generation or timestamp and
    /// an uninitialized candidate return `RestoreChanged`.
    /// Validate the returned payload and obtain explicit approval before calling
    /// `restore_snapshot` with those bytes and token.
    pub fn prepare_snapshot_candidate_restore(
        &self,
        id: &str,
        expected_generation: &str,
        expected_modified_at: f64,
    ) -> Result<PreparedSnapshotRestore, Failure> {
        let (source, stem) =
            parse_id(id).ok_or_else(|| Failure::new(ErrorCode::InvalidConfiguration))?;
        let _lease = self.lock()?;
        let (snapshot, modified_at) = self.read_candidate_locked(source, stem)?;
        let payload = snapshot
            .payload
            .filter(|_| {
                snapshot.generation.as_deref() == Some(expected_generation)
                    && modified_at == expected_modified_at
            })
            .ok_or_else(|| Failure::new(ErrorCode::RestoreChanged))?;
        let token = self.prepare_restore_locked(&payload)?;
        Ok(PreparedSnapshotRestore { payload, token })
    }

    fn read_candidate_locked(
        &self,
        source: SnapshotCandidateSource,
        stem: &str,
    ) -> Result<(Snapshot, f64), Failure> {
        let directory = self.root().join(source.directory());
        let path = directory.join(format!("{stem}.sqlite"));
        let mut identity = None;
        let result = (|| {
            if !filesystem::exists(&directory)? {
                return Err(Failure::new(ErrorCode::SnapshotCandidateMissing));
            }
            filesystem::existing_directory(&directory)?;
            if !filesystem::exists(&path)? {
                return Err(Failure::new(ErrorCode::SnapshotCandidateMissing));
            }
            filesystem::check_raw_family_size(&path)?;
            let workspace = tempfile::Builder::new()
                .prefix("configuration-inspection-")
                .tempdir()?;
            let metadata = filesystem::copy_family_into(&path, workspace.path(), false)?
                .ok_or_else(|| Failure::new(ErrorCode::SnapshotCandidateMissing))?;
            let staged = workspace.path().join(path.file_name().unwrap());
            let expected = filesystem::family_fingerprint(&staged)?;
            identity = Some(expected);
            let modified_at = filesystem::modification_time(&metadata)?;
            let snapshot = database::read_snapshot(
                &staged,
                &self.configuration,
                database::SnapshotRead::InspectionCopy,
            );
            // Bind the result to the bytes captured before SQLite could recover the copy.
            filesystem::require_family_revision(&path, expected)?;
            Ok((snapshot?, modified_at))
        })();
        result.map_err(|error| source_failure(&path, identity, error))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn disappearance_and_changed_source_are_distinct_from_genuine_io_failure() {
        let root = tempfile::tempdir().unwrap();
        let path = root.path().join("candidate.sqlite");
        fs::write(&path, b"before").unwrap();
        let expected = filesystem::family_fingerprint(&path).unwrap();
        assert_eq!(
            source_failure(&path, Some(expected), Failure::new(ErrorCode::IoFailure)).code,
            ErrorCode::IoFailure
        );
        fs::write(&path, b"after").unwrap();
        assert_eq!(
            source_failure(&path, Some(expected), Failure::new(ErrorCode::IoFailure)).code,
            ErrorCode::Busy
        );
        assert_eq!(
            source_failure(&path, Some(expected), Failure::new(ErrorCode::Busy)).code,
            ErrorCode::Busy
        );
        fs::remove_file(&path).unwrap();
        assert_eq!(
            source_failure(&path, Some(expected), Failure::new(ErrorCode::Busy)).code,
            ErrorCode::SnapshotCandidateMissing
        );
        assert_eq!(
            source_failure(
                &path,
                Some(expected),
                Failure::new(ErrorCode::OwnerMismatch)
            )
            .code,
            ErrorCode::OwnerMismatch
        );
    }
}
