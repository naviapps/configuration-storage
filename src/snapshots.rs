//! Listing and reading of every snapshot file in the store, selected or not.

use crate::{
    ErrorKind, Generation, MAX_PAGE_SIZE, Result, Snapshot, Store,
    files::{self, LEGACY_BACKUP_FILE, LEGACY_BACKUP_STEM, Layout},
    format,
    snapshot::Record,
};
use std::{collections::BTreeMap, fs, time::SystemTime};

const BACKUP_PREFIX: &str = "backup:";
const NATIVE_PREFIX: &str = "native:";

/// Which part of the store holds a snapshot.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
#[cfg_attr(feature = "serde", derive(serde::Serialize, serde::Deserialize))]
#[cfg_attr(feature = "serde", serde(rename_all = "camelCase"))]
pub enum SnapshotSource {
    /// The current payload and the ones that restores replaced.
    Generation,
    /// The current backup and the ones that were kept.
    Backup,
}

/// A snapshot file found in the store. Its contents have not been checked.
#[derive(Clone, Debug, PartialEq, Eq)]
#[non_exhaustive]
pub struct SnapshotRef {
    /// An opaque ID for [`Store::read_snapshot`] and [`Store::review_snapshot`].
    pub id: String,
    /// Where the file is.
    pub source: SnapshotSource,
    /// Whether it is the current payload or backup, or `None` if that cannot be determined.
    pub selected: Option<bool>,
}

/// Part of a snapshot listing, ordered by ID.
#[derive(Clone, Debug, PartialEq, Eq)]
#[non_exhaustive]
pub struct SnapshotPage {
    /// The snapshots on this page.
    pub snapshots: Vec<SnapshotRef>,
    /// Pass this as `after` to get the next page. `None` on the last page.
    pub next: Option<String>,
}

/// A verified snapshot read from the store.
#[derive(Clone, Debug, PartialEq, Eq)]
#[non_exhaustive]
pub struct RetainedSnapshot {
    /// The bytes and their generation.
    pub snapshot: Snapshot,
    /// Where the file is.
    pub source: SnapshotSource,
    /// Whether it is the current payload or backup, or `None` if that cannot be determined.
    pub selected: Option<bool>,
    /// When the file was last written.
    pub modified_at: SystemTime,
}

/// What the caller extracted from one snapshot.
#[derive(Clone, Debug, PartialEq, Eq)]
#[non_exhaustive]
pub struct SnapshotSummary<T> {
    /// An opaque ID for [`Store::review_snapshot`].
    pub id: String,
    /// The generation that was summarized.
    pub generation: Generation,
    /// When the file was last written.
    pub modified_at: SystemTime,
    /// The caller's value.
    pub summary: T,
}

/// Part of a summarized listing.
#[derive(Clone, Debug, PartialEq, Eq)]
#[non_exhaustive]
pub struct SnapshotSummaryPage<T> {
    /// The snapshots that could be summarized. This can be empty before the last page.
    pub entries: Vec<SnapshotSummary<T>>,
    /// Whether any snapshot on this page was unreadable or rejected.
    pub skipped: bool,
    /// Pass this as `after` to get the next page. `None` on the last page.
    pub next: Option<String>,
}

impl SnapshotSource {
    const ALL: [Self; 2] = [Self::Generation, Self::Backup];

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
        files::canonical_uuid(stem)
            || (layout == Layout::Legacy && self == Self::Backup && stem == LEGACY_BACKUP_STEM)
    }
}

fn layout_prefix(layout: Layout) -> &'static str {
    match layout {
        Layout::Legacy => "",
        Layout::Native => NATIVE_PREFIX,
    }
}

fn parse_id(id: &str) -> Result<(Layout, SnapshotSource, &str)> {
    let (layout, id) = match id.strip_prefix(NATIVE_PREFIX) {
        Some(id) => (Layout::Native, id),
        None => (Layout::Legacy, id),
    };
    let (source, stem) = match id.strip_prefix(BACKUP_PREFIX) {
        Some(stem) => (SnapshotSource::Backup, stem),
        None => (SnapshotSource::Generation, id),
    };
    if !source.accepts(layout, stem) {
        return Err(ErrorKind::InvalidInput.into());
    }
    Ok((layout, source, stem))
}

impl Store {
    /// List the snapshot files, including those that restores and rebuilt backups left behind.
    ///
    /// Ordinary saves overwrite the current file, so this is not a history of saves. `source`
    /// limits the listing to one part of the store, which keeps working if the other part cannot
    /// be read. `limit` is 1 to [`MAX_PAGE_SIZE`], and `after` continues an earlier page with
    /// the same `source`.
    pub fn snapshots(
        &self,
        source: Option<SnapshotSource>,
        after: Option<&str>,
        limit: usize,
    ) -> Result<SnapshotPage> {
        let (_lock, layout) = self.lock_listing(source, after, limit)?;
        let (ids, next) = self.list_ids(layout, source, after, limit)?;
        let mut selections = BTreeMap::new();
        let snapshots = ids
            .into_iter()
            .map(|(id, source)| {
                let selected = selections
                    .entry(source.prefix())
                    .or_insert_with(|| self.selected_id(source, layout))
                    .as_ref()
                    .map(|selected| *selected == id);
                SnapshotRef {
                    id,
                    source,
                    selected,
                }
            })
            .collect();
        Ok(SnapshotPage { snapshots, next })
    }

    /// List snapshots with a value computed from each payload.
    ///
    /// `summarize` returns `None` to leave a snapshot out. Only one payload is in memory at a
    /// time, and the store is not locked during the call. The other arguments are those of
    /// [`Store::snapshots`].
    pub fn summarize_snapshots<T>(
        &self,
        source: Option<SnapshotSource>,
        after: Option<&str>,
        limit: usize,
        mut summarize: impl FnMut(&[u8]) -> Option<T>,
    ) -> Result<SnapshotSummaryPage<T>> {
        let (ids, next) = {
            let (_lock, layout) = self.lock_listing(source, after, limit)?;
            self.list_ids(layout, source, after, limit)?
        };
        let count = ids.len();
        let entries: Vec<_> = ids
            .into_keys()
            .filter_map(|id| {
                let (record, modified_at) = {
                    let (_lock, layout) = self.lock().ok()?;
                    self.read_retained(layout, &id).ok()?
                };
                Some(SnapshotSummary {
                    id,
                    generation: record.generation,
                    modified_at,
                    summary: summarize(&record.payload)?,
                })
            })
            .collect();
        Ok(SnapshotSummaryPage {
            skipped: entries.len() != count,
            entries,
            next,
        })
    }

    /// Read and verify one listed snapshot without changing anything.
    pub fn read_snapshot(&self, id: &str) -> Result<RetainedSnapshot> {
        let (_, source, _) = parse_id(id)?;
        let (_lock, layout) = self.lock()?;
        let (record, modified_at) = self.read_retained(layout, id)?;
        Ok(RetainedSnapshot {
            snapshot: record.into_snapshot(),
            source,
            selected: self
                .selected_id(source, layout)
                .map(|selected| selected == id),
            modified_at,
        })
    }

    fn lock_listing(
        &self,
        source: Option<SnapshotSource>,
        after: Option<&str>,
        limit: usize,
    ) -> Result<(files::StoreLock, Layout)> {
        let cursor_source = after
            .map(parse_id)
            .transpose()?
            .map(|(_, source, _)| source);
        if !(1..=MAX_PAGE_SIZE).contains(&limit)
            || (source.is_some() && cursor_source.is_some() && source != cursor_source)
        {
            return Err(ErrorKind::InvalidInput.into());
        }
        self.lock()
    }

    /// Collect one page of IDs, holding at most one more than the limit.
    fn list_ids(
        &self,
        layout: Layout,
        source: Option<SnapshotSource>,
        after: Option<&str>,
        limit: usize,
    ) -> Result<(BTreeMap<String, SnapshotSource>, Option<String>)> {
        let layouts: &[Layout] = match layout {
            Layout::Legacy => &[Layout::Legacy],
            Layout::Native => &[Layout::Legacy, Layout::Native],
        };
        let mut ids = BTreeMap::new();
        for &layout in layouts {
            for source in SnapshotSource::ALL
                .into_iter()
                .filter(|candidate| source.is_none_or(|source| source == *candidate))
            {
                let directory = self.root().join(source.directory(layout));
                if !files::exists(&directory)? {
                    continue;
                }
                files::existing_directory(&directory)?;
                for entry in fs::read_dir(&directory)? {
                    let entry = entry?;
                    if !entry.file_type()?.is_file() {
                        continue;
                    }
                    let name = entry.file_name();
                    let Some(stem) = name
                        .to_str()
                        .and_then(|name| layout.snapshot_stem(name))
                        .filter(|stem| source.accepts(layout, stem))
                    else {
                        continue;
                    };
                    let id = source.id(layout, stem);
                    if after.is_none_or(|after| id.as_str() > after) {
                        ids.insert(id, source);
                        if ids.len() > limit + 1 {
                            ids.pop_last();
                        }
                    }
                }
            }
        }
        let mut next = None;
        if ids.len() > limit {
            ids.pop_last();
            next = ids.last_key_value().map(|(id, _)| id.clone());
        }
        Ok((ids, next))
    }

    /// Selection is only informative here, so a failed lookup must not hide readable data.
    fn selected_id(&self, source: SnapshotSource, layout: Layout) -> Option<String> {
        let layout = match source {
            SnapshotSource::Generation => layout,
            SnapshotSource::Backup => files::backup_layout(self.root(), None, layout).ok()?,
        };
        let marker = self.root().join(source.selector(layout));
        let selected = files::read_selector(&marker, |stem| source.id(layout, stem)).ok()?;
        if selected.is_some() || layout != Layout::Legacy || source != SnapshotSource::Backup {
            return selected;
        }
        // Legacy stores could have a single backup with a fixed name and no selector.
        let directory = self.root().join(source.directory(layout));
        files::existing_directory(&directory).ok()?;
        (files::exists(&directory.join(LEGACY_BACKUP_FILE)).ok()?
            && files::legacy_backup_only(&directory).ok()?)
        .then(|| source.id(layout, LEGACY_BACKUP_STEM))
    }

    pub(crate) fn read_retained(
        &self,
        store_layout: Layout,
        id: &str,
    ) -> Result<(Record, SystemTime)> {
        let (layout, source, stem) = parse_id(id)?;
        if store_layout == Layout::Legacy && layout == Layout::Native {
            return Err(ErrorKind::SnapshotNotFound.into());
        }
        let directory = self.root().join(source.directory(layout));
        let path = directory.join(layout.snapshot_filename(stem));
        let read = || {
            if !files::exists(&directory)? {
                return Err(ErrorKind::SnapshotNotFound.into());
            }
            files::existing_directory(&directory)?;
            if !files::exists(&path)? {
                return Err(ErrorKind::SnapshotNotFound.into());
            }
            let (record, metadata) = match layout {
                #[cfg(feature = "legacy-sqlite")]
                Layout::Legacy => {
                    files::check_raw_family_size(&path)?;
                    crate::legacy::read_captured(&path, &self.options, None)?
                }
                #[cfg(not(feature = "legacy-sqlite"))]
                Layout::Legacy => return Err(ErrorKind::LegacyFormat.into()),
                Layout::Native => format::read_with_metadata(&path, &self.options)?,
            };
            Ok((record, metadata.modified()?))
        };
        read().map_err(|error: crate::Error| {
            let vanished = matches!(
                error.kind(),
                ErrorKind::Io | ErrorKind::Busy | ErrorKind::Damaged
            ) && matches!(files::exists(&path), Ok(false));
            if vanished {
                ErrorKind::SnapshotNotFound.into()
            } else {
                error
            }
        })
    }
}
