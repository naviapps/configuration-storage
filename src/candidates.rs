//! Explicit bounded inspection of managed snapshot files; never chooses a recovery policy.
use crate::{
    ConfigurationStore, ErrorCode, Failure, MAXIMUM_CANDIDATES_PER_PAGE, PreparedSnapshotRestore,
    SnapshotCandidate, SnapshotCandidatePage, SnapshotCandidateReference, SnapshotCandidateSource,
    SnapshotSummary, SnapshotSummaryPage,
    filesystem::{self, LEGACY_BACKUP_FILE, LEGACY_BACKUP_STEM, Layout},
    native_snapshot,
    snapshot::VerifiedSnapshot,
};
use std::{collections::BTreeMap, fs};
const BACKUP_PREFIX: &str = "backup:";
const NATIVE_PREFIX: &str = "native:";

impl SnapshotCandidateSource {
    fn directory(self, layout: Layout) -> &'static str {
        match self {
            Self::Generation => layout.generations(),
            Self::Backup => layout.backups(),
        }
    }

    fn selector(self, layout: Layout) -> &'static str {
        match self {
            Self::Generation => layout.active_generation(),
            Self::Backup => layout.active_backup(),
        }
    }

    fn prefix(self) -> &'static str {
        match self {
            Self::Generation => "",
            Self::Backup => BACKUP_PREFIX,
        }
    }

    fn id(self, layout: Layout, stem: &str) -> String {
        [layout_prefix(layout), self.prefix(), stem].concat()
    }

    fn accepts(self, layout: Layout, stem: &str) -> bool {
        filesystem::canonical_uuid(stem)
            || (layout == Layout::Legacy && self == Self::Backup && stem == LEGACY_BACKUP_STEM)
    }
}

fn layout_prefix(layout: Layout) -> &'static str {
    match layout {
        Layout::Legacy => "",
        Layout::Native => NATIVE_PREFIX,
    }
}

fn parse_id(id: &str) -> Option<(Layout, SnapshotCandidateSource, &str)> {
    let (layout, id) = match id.strip_prefix(NATIVE_PREFIX) {
        Some(value) => (Layout::Native, value),
        None => (Layout::Legacy, id),
    };
    let (source, stem) = match id.strip_prefix(BACKUP_PREFIX) {
        Some(stem) => (SnapshotCandidateSource::Backup, stem),
        None => (SnapshotCandidateSource::Generation, id),
    };
    source
        .accepts(layout, stem)
        .then_some((layout, source, stem))
}

impl ConfigurationStore {
    /// Selection is advisory for read-only candidates. A failed lookup must
    /// not prevent listing or reading independently verifiable data.
    fn candidate_selection(
        &self,
        source: SnapshotCandidateSource,
        layout: Layout,
    ) -> Option<String> {
        self.read_candidate_selection(source, layout).ok().flatten()
    }

    /// Only used for candidate metadata, never to authorize a write or restore.
    fn read_candidate_selection(
        &self,
        source: SnapshotCandidateSource,
        store_layout: Layout,
    ) -> Result<Option<String>, Failure> {
        let layout = match source {
            SnapshotCandidateSource::Generation => store_layout,
            SnapshotCandidateSource::Backup => {
                filesystem::backup_layout(self.root(), None, store_layout)?
            }
        };
        let marker = self.root().join(source.selector(layout));
        let selected = filesystem::read_selector(&marker, |stem| source.id(layout, stem))?;
        if selected.is_none()
            && layout == Layout::Legacy
            && source == SnapshotCandidateSource::Backup
        {
            let directory = self.root().join(source.directory(layout));
            if filesystem::exists(&directory)? {
                filesystem::existing_directory(&directory)?;
                if filesystem::exists(&directory.join(LEGACY_BACKUP_FILE))?
                    && filesystem::legacy_backup_only(&directory)?
                {
                    return Ok(Some(source.id(layout, LEGACY_BACKUP_STEM)));
                }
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
        self.list_candidate_references(limit, after, source, true)
    }

    fn list_candidate_references(
        &self,
        limit: usize,
        after: Option<&str>,
        source: Option<SnapshotCandidateSource>,
        include_selection: bool,
    ) -> Result<SnapshotCandidatePage, Failure> {
        if !(1..=MAXIMUM_CANDIDATES_PER_PAGE).contains(&limit)
            || after.is_some_and(|value| {
                parse_id(value).is_none_or(|(_, cursor_source, _)| {
                    source.is_some_and(|requested| requested != cursor_source)
                })
            })
        {
            return Err(Failure::new(ErrorCode::InvalidConfiguration));
        }
        let (_lease, layout) = self.lock()?;
        let layouts: &[Layout] = match layout {
            Layout::Legacy => &[Layout::Legacy],
            Layout::Native => &[Layout::Legacy, Layout::Native],
        };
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
        for &file_layout in layouts {
            for &source in sources {
                let directory = self.root().join(source.directory(file_layout));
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
                    let Some(stem) = name
                        .to_str()
                        .and_then(|name| file_layout.snapshot_stem(name))
                    else {
                        continue;
                    };
                    if !source.accepts(file_layout, stem) {
                        continue;
                    }
                    // Compare the full ID without allocating for entries before
                    // the cursor or beyond the bounded result.
                    let key = || {
                        layout_prefix(file_layout)
                            .bytes()
                            .chain(source.prefix().bytes())
                            .chain(stem.bytes())
                    };
                    if after.is_some_and(|cursor| key().le(cursor.bytes()))
                        || (ids.len() > limit && key().ge(ids.last_key_value().unwrap().0.bytes()))
                    {
                        continue;
                    }
                    ids.insert(source.id(file_layout, stem), source);
                    if ids.len() > limit + 1 {
                        ids.pop_last();
                    }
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
            let is_selected = if include_selection {
                let cache = match source {
                    SnapshotCandidateSource::Generation => &mut generations,
                    SnapshotCandidateSource::Backup => &mut backups,
                };
                cache
                    .get_or_insert_with(|| self.candidate_selection(source, layout))
                    .as_ref()
                    .map(|selected| selected == &id)
            } else {
                None
            };
            candidates.push(SnapshotCandidateReference {
                is_selected,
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
        let page = self.list_candidate_references(limit, after, source, false)?;
        let candidate_count = page.candidates.len();
        let entries: Vec<_> = page
            .candidates
            .into_iter()
            .filter_map(|candidate| {
                let (file_layout, source, stem) = parse_id(&candidate.id)?;
                let (snapshot, modified_at) = {
                    let (_lease, layout) = self.lock().ok()?;
                    self.read_candidate_locked(layout, file_layout, source, stem)
                        .ok()?
                };
                Some(SnapshotSummary {
                    id: candidate.id,
                    generation: snapshot.generation,
                    modified_at,
                    summary: summarize(&snapshot.payload)?,
                })
            })
            .collect();
        Ok(SnapshotSummaryPage {
            skipped: entries.len() != candidate_count,
            entries,
            next_cursor: page.next_cursor,
        })
    }

    /// Verifies native snapshots directly and inspects SQLite families in a private copy.
    /// Original main/journal/WAL/SHM files are never opened by SQLite or modified.
    pub fn read_snapshot_candidate(&self, id: &str) -> Result<SnapshotCandidate, Failure> {
        let (file_layout, source, stem) =
            parse_id(id).ok_or_else(|| Failure::new(ErrorCode::InvalidConfiguration))?;
        let (_lease, layout) = self.lock()?;
        let (snapshot, modified_at) =
            self.read_candidate_locked(layout, file_layout, source, stem)?;
        Ok(SnapshotCandidate {
            id: id.to_owned(),
            source,
            snapshot: snapshot.into_snapshot(),
            modified_at,
            is_selected: self
                .candidate_selection(source, layout)
                .map(|selected| selected == id),
        })
    }

    /// Starts a restore review from a candidate ID and binds its verified bytes to
    /// the current raw selection under one store lease.
    /// Validate the returned payload and obtain explicit approval before calling
    /// `restore_snapshot` with those bytes and token.
    pub fn review_snapshot_candidate(&self, id: &str) -> Result<PreparedSnapshotRestore, Failure> {
        self.prepare_candidate_restore(id, None)
    }

    /// Rechecks a listed candidate and binds its original bytes to the current raw
    /// selection under one store lease. A mismatched generation or timestamp
    /// returns `RestoreChanged`.
    /// Validate the returned payload and obtain explicit approval before calling
    /// `restore_snapshot` with those bytes and token.
    pub fn prepare_snapshot_candidate_restore(
        &self,
        id: &str,
        expected_generation: &str,
        expected_modified_at: f64,
    ) -> Result<PreparedSnapshotRestore, Failure> {
        self.prepare_candidate_restore(id, Some((expected_generation, expected_modified_at)))
    }

    fn prepare_candidate_restore(
        &self,
        id: &str,
        expected: Option<(&str, f64)>,
    ) -> Result<PreparedSnapshotRestore, Failure> {
        let (file_layout, source, stem) =
            parse_id(id).ok_or_else(|| Failure::new(ErrorCode::InvalidConfiguration))?;
        let (_lease, layout) = self.lock()?;
        let (snapshot, modified_at) =
            self.read_candidate_locked(layout, file_layout, source, stem)?;
        if expected.is_some_and(|(generation, timestamp)| {
            snapshot.generation != generation || modified_at != timestamp
        }) {
            return Err(Failure::new(ErrorCode::RestoreChanged));
        }
        let payload = snapshot.payload;
        let token = self.prepare_restore_locked(self.layout()?, &payload)?;
        Ok(PreparedSnapshotRestore { payload, token })
    }

    fn read_candidate_locked(
        &self,
        store_layout: Layout,
        layout: Layout,
        source: SnapshotCandidateSource,
        stem: &str,
    ) -> Result<(VerifiedSnapshot, f64), Failure> {
        if store_layout == Layout::Legacy && layout == Layout::Native {
            return Err(Failure::new(ErrorCode::SnapshotCandidateMissing));
        }
        let directory = self.root().join(source.directory(layout));
        let path = directory.join(layout.snapshot_filename(stem));
        let result = (|| {
            if !filesystem::exists(&directory)? {
                return Err(Failure::new(ErrorCode::SnapshotCandidateMissing));
            }
            filesystem::existing_directory(&directory)?;
            if !filesystem::exists(&path)? {
                return Err(Failure::new(ErrorCode::SnapshotCandidateMissing));
            }
            let (snapshot, metadata) = match layout {
                #[cfg(feature = "legacy-sqlite")]
                Layout::Legacy => {
                    filesystem::check_raw_family_size(&path)?;
                    crate::legacy_sqlite::read_captured(&path, &self.configuration, None)?
                }
                #[cfg(not(feature = "legacy-sqlite"))]
                Layout::Legacy => return Err(Failure::new(ErrorCode::LegacyMigrationRequired)),
                Layout::Native => native_snapshot::read_with_metadata(&path, &self.configuration)?,
            };
            Ok((snapshot, filesystem::modification_time(&metadata)?))
        })();
        result.map_err(|error: Failure| {
            if matches!(
                error.code,
                ErrorCode::IoFailure | ErrorCode::Busy | ErrorCode::InvalidStoredData
            ) && matches!(filesystem::exists(&path), Ok(false))
            {
                return Failure::new(ErrorCode::SnapshotCandidateMissing);
            }
            error
        })
    }
}
