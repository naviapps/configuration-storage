use crate::{Configuration, ErrorCode, Failure, Snapshot, digest_hex, hash_length_prefixed};
use rusqlite::{Connection, OpenFlags, Transaction, TransactionBehavior, params, types::ValueRef};
use sha2::{Digest, Sha256};
use std::{
    io::{Read, Seek, SeekFrom},
    path::Path,
    time::Duration,
};
use uuid::Uuid;

const STORE_SCHEMA: &str = "CREATE TABLE store_state (id INTEGER PRIMARY KEY CHECK(id=1), owner TEXT NOT NULL, generation TEXT NOT NULL, payload BLOB NOT NULL, digest TEXT NOT NULL)";

pub(crate) fn digest(data: &[u8]) -> String {
    digest_hex(Sha256::digest(data).into())
}
/// Opaque editing identity, bound to both the stored write nonce and verified bytes.
fn generation(owner: &str, nonce: &str, checksum: &str) -> String {
    let mut hash = Sha256::new();
    hash.update(b"configuration-storage:generation:v1\0");
    for part in [owner, nonce, checksum] {
        hash_length_prefixed(&mut hash, part.as_bytes());
    }
    digest_hex(hash.finalize().into())
}

/// This store uses single-database transactions. A rollback journal that names
/// a super-journal can make SQLite open or delete files outside the managed family.
/// Reject the reference without resolving it, for both live and copied databases.
fn refuse_external_journal(path: &Path) -> Result<(), Failure> {
    let journal = crate::filesystem::family_member(path, "-journal");
    if !crate::filesystem::exists(&journal)? {
        return Ok(());
    }
    let mut file = crate::filesystem::open_regular(&journal)?;
    if file.metadata()?.len() < 16 {
        return Ok(());
    }
    file.seek(SeekFrom::End(-16))?;
    let mut footer = [0; 16];
    file.read_exact(&mut footer)?;
    if footer[8..] == [0xd9, 0xd5, 0x05, 0xf9, 0x20, 0xa1, 0x63, 0xd7]
        && u32::from_be_bytes(footer[..4].try_into().unwrap()) != 0
    {
        return Err(Failure::new(ErrorCode::InvalidStoredData));
    }
    Ok(())
}

pub(crate) fn open(path: &Path, write: bool) -> Result<Connection, Failure> {
    crate::filesystem::regular(path)?;
    crate::filesystem::check_raw_family_size(path)?;
    refuse_external_journal(path)?;
    let connection = Connection::open_with_flags(
        path,
        if write {
            OpenFlags::SQLITE_OPEN_READ_WRITE
        } else {
            OpenFlags::SQLITE_OPEN_READ_ONLY
        },
    )?;
    connection.busy_timeout(Duration::from_millis(100))?;
    if write {
        connection.execute_batch("PRAGMA synchronous=EXTRA; PRAGMA fullfsync=ON;")?;
    }
    Ok(connection)
}
/// Initializes a file exclusively reserved by the caller, without creating a missing path.
pub(crate) fn initialize(
    path: &Path,
    configuration: &Configuration,
    payload: &[u8],
) -> Result<String, Failure> {
    initialize_database(path, |transaction| {
        write(transaction, configuration, payload)
    })
}

/// A checkpoint retains the exact editing identity of the verified source.
pub(crate) fn initialize_checkpoint(
    path: &Path,
    configuration: &Configuration,
    source: &VerifiedSnapshot,
) -> Result<(), Failure> {
    initialize_database(path, |transaction| {
        let changed = write_row(
            transaction,
            configuration,
            &source.payload,
            &source.nonce,
            &source.checksum,
        )?;
        if changed != 1 {
            return Err(Failure::new(ErrorCode::InvalidStoredData));
        }
        Ok(())
    })?;
    crate::filesystem::sync_file(path)
}

fn initialize_database<T>(
    path: &Path,
    write: impl FnOnce(&Transaction<'_>) -> Result<T, Failure>,
) -> Result<T, Failure> {
    let mut connection = open(path, true)?;
    let transaction = connection.transaction_with_behavior(TransactionBehavior::Immediate)?;
    transaction.execute_batch(STORE_SCHEMA)?;
    transaction.execute_batch("PRAGMA user_version=1;")?;
    let result = write(&transaction)?;
    transaction.commit()?;
    connection.close().map_err(|(_, error)| error)?;
    Ok(result)
}

pub(crate) fn update(
    path: &Path,
    configuration: &Configuration,
    expected_generation: Option<&str>,
    payload: &[u8],
) -> Result<String, Failure> {
    let mut connection = open(path, true)?;
    let transaction = connection.transaction_with_behavior(TransactionBehavior::Immediate)?;
    let unchanged = read(
        &transaction,
        configuration,
        |bytes, checksum| verify_checksum(bytes, checksum).then_some(()),
        |row, ()| {
            if Some(row.generation.as_str()) != expected_generation {
                return Err(Failure::new(ErrorCode::Conflict));
            }
            Ok((row.payload == payload).then_some(row.generation))
        },
    )?;
    if let Some(generation) = unchanged {
        return Ok(generation);
    }
    let generation = write(&transaction, configuration, payload)?;
    transaction.commit()?;
    Ok(generation)
}

fn write(
    transaction: &Transaction<'_>,
    configuration: &Configuration,
    payload: &[u8],
) -> Result<String, Failure> {
    let nonce = Uuid::new_v4().to_string();
    let checksum = digest(payload);
    let changed = write_row(transaction, configuration, payload, &nonce, &checksum)?;
    accepted_write(
        transaction,
        configuration,
        &generation(&configuration.owner, &nonce, &checksum),
        payload,
        &checksum,
        changed,
    )
}

fn write_row(
    transaction: &Transaction<'_>,
    configuration: &Configuration,
    payload: &[u8],
    nonce: &str,
    checksum: &str,
) -> Result<usize, Failure> {
    // Within this transaction the caller either created the table or verified its single row.
    Ok(transaction.execute(
        "INSERT INTO store_state VALUES(1,?1,?2,?3,?4)
         ON CONFLICT(id) DO UPDATE SET generation=excluded.generation,
                                     payload=excluded.payload, digest=excluded.digest",
        params![configuration.owner, nonce, payload, checksum],
    )?)
}

/// Check the stored envelope inside the write transaction before acknowledging it.
pub(crate) fn accepted_write(
    transaction: &Transaction<'_>,
    configuration: &Configuration,
    expected_generation: &str,
    expected_payload: &[u8],
    expected_checksum: &str,
    changed: usize,
) -> Result<String, Failure> {
    if changed != 1 {
        return Err(Failure::new(ErrorCode::InvalidStoredData));
    }
    read(
        transaction,
        configuration,
        |payload, checksum| {
            (payload == expected_payload && checksum == expected_checksum).then_some(())
        },
        |row, ()| {
            if row.generation != expected_generation {
                return Err(Failure::new(ErrorCode::InvalidStoredData));
            }
            Ok(row.generation)
        },
    )
}

pub(crate) fn snapshot(generation: String, payload: &[u8]) -> Snapshot {
    Snapshot {
        generation: Some(generation),
        payload: Some(payload.to_vec()),
    }
}

fn read<T, V>(
    connection: &Connection,
    configuration: &Configuration,
    verify_payload: impl FnOnce(&[u8], &str) -> Option<V>,
    project: impl FnOnce(VerifiedRow<'_>, V) -> Result<T, Failure>,
) -> Result<T, Failure> {
    if connection.query_row("PRAGMA user_version", [], |r| r.get::<_, i64>(0))? != 1 {
        return Err(Failure::new(ErrorCode::UnsupportedFormatVersion));
    }
    // Reject any additional schema object without copying untrusted SQL text into Rust.
    let mut schema = connection.prepare(
        "SELECT type='table' AND name='store_state' AND sql=?1 FROM sqlite_master LIMIT 2",
    )?;
    let mut rows = schema.query([STORE_SCHEMA])?;
    if rows
        .next()?
        .map(|row| row.get::<_, Option<bool>>(0))
        .transpose()?
        .flatten()
        != Some(true)
        || rows.next()?.is_some()
    {
        return Err(Failure::new(ErrorCode::InvalidStoredData));
    }
    // Compare ownership without materializing it. Limit UUID text to its longest
    // accepted representation (urn:uuid: plus a hyphenated UUID). Count characters
    // independently of the database encoding and reject NUL, which truncates length().
    // Return the payload only for the owned, bounded blob in the singleton row.
    let mut statement = connection.prepare(
        "SELECT CASE WHEN typeof(owner)='text' THEN owner=?1 END,
                CASE WHEN length(generation)<=45 AND instr(generation,char(0))=0 THEN generation END,
                CASE WHEN length(digest)=64 AND instr(digest,char(0))=0 THEN digest END,
                CASE WHEN typeof(owner)='text' AND owner=?1
                          AND typeof(payload)='blob' AND length(payload)<=?2 THEN payload END
         FROM store_state
         WHERE id=1 AND NOT EXISTS (SELECT 1 FROM store_state WHERE id<>1)",
    )?;
    let mut rows = statement.query(params![
        configuration.owner,
        configuration.maximum_payload_bytes as i64
    ])?;
    let row = rows
        .next()?
        .ok_or_else(|| Failure::new(ErrorCode::InvalidStoredData))?;
    match row.get::<_, Option<bool>>(0)? {
        Some(true) => {}
        Some(false) => return Err(Failure::new(ErrorCode::OwnerMismatch)),
        None => return Err(Failure::new(ErrorCode::InvalidStoredData)),
    }
    let (nonce, checksum): (String, String) = (row.get(1)?, row.get(2)?);
    if Uuid::parse_str(&nonce).is_err() {
        return Err(Failure::new(ErrorCode::InvalidStoredData));
    }
    let ValueRef::Blob(payload) = row.get_ref(3)? else {
        return Err(Failure::new(ErrorCode::InvalidStoredData));
    };
    let verified = verify_payload(payload, &checksum)
        .ok_or_else(|| Failure::new(ErrorCode::InvalidStoredData))?;
    project(
        VerifiedRow {
            generation: generation(&configuration.owner, &nonce, &checksum),
            payload,
            nonce,
            checksum,
        },
        verified,
    )
}

fn verify_checksum(payload: &[u8], checksum: &str) -> bool {
    digest(payload) == checksum
}

pub(crate) struct VerifiedRow<'a> {
    pub generation: String,
    pub payload: &'a [u8],
    nonce: String,
    checksum: String,
}

impl VerifiedRow<'_> {
    pub(crate) fn into_owned(self) -> VerifiedSnapshot {
        VerifiedSnapshot {
            generation: self.generation,
            payload: self.payload.to_vec(),
            nonce: self.nonce,
            checksum: self.checksum,
        }
    }
}

/// The exact initialized primary row verified before preparing a checkpoint.
pub(crate) struct VerifiedSnapshot {
    generation: String,
    payload: Vec<u8>,
    nonce: String,
    checksum: String,
}

impl VerifiedSnapshot {
    pub(crate) fn into_snapshot(self) -> Snapshot {
        Snapshot {
            generation: Some(self.generation),
            payload: Some(self.payload),
        }
    }
}

pub(crate) enum SnapshotRead<'a> {
    Live,
    VerifiedReadOnly,
    CheckpointOf(&'a VerifiedSnapshot),
    /// Only for a disposable copy: opening SQLite may consume its copied sidecars.
    InspectionCopy,
}

pub(crate) fn read_snapshot(
    path: &Path,
    configuration: &Configuration,
    mode: SnapshotRead<'_>,
) -> Result<Snapshot, Failure> {
    with_snapshot(path, configuration, mode, |row, _| {
        Ok(snapshot(row.generation, row.payload))
    })
}

/// Project verified bytes while SQLite still owns them.
pub(crate) fn with_snapshot<T>(
    path: &Path,
    configuration: &Configuration,
    mode: SnapshotRead<'_>,
    project: impl FnOnce(VerifiedRow<'_>, bool) -> Result<T, Failure>,
) -> Result<T, Failure> {
    let mut connection = open(
        path,
        matches!(mode, SnapshotRead::Live | SnapshotRead::InspectionCopy),
    )?;
    let transaction = connection.transaction()?;
    if !matches!(mode, SnapshotRead::Live) {
        let status: String = transaction.query_row("PRAGMA integrity_check", [], |r| r.get(0))?;
        if status != "ok" {
            return Err(Failure::new(ErrorCode::InvalidStoredData));
        }
    }
    let result = read(
        &transaction,
        configuration,
        |payload, checksum| {
            // Reuse the primary's checksum and exact byte comparison together.
            // A different row must still pass its own integrity check.
            if let SnapshotRead::CheckpointOf(previous) = mode
                && previous.checksum == checksum
                && previous.payload == payload
            {
                return Some(true);
            }
            verify_checksum(payload, checksum).then_some(false)
        },
        |row, matched_payload| {
            let matches_checkpoint = matched_payload
                && matches!(mode, SnapshotRead::CheckpointOf(previous)
                    if previous.generation == row.generation);
            project(row, matches_checkpoint)
        },
    )?;
    transaction.commit()?;
    Ok(result)
}
