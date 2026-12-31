//! Read-only support for stores that kept their snapshots in SQLite.

use crate::{
    Error, ErrorKind, Generation, Options, Result, files,
    snapshot::{Record, payload_checksum},
};
use rusqlite::{Connection, OpenFlags, params, types::ValueRef};
use std::{
    io::{Read, Seek, SeekFrom},
    path::Path,
    time::Duration,
};
use uuid::Uuid;

const STORE_SCHEMA: &str = "CREATE TABLE store_state (id INTEGER PRIMARY KEY CHECK(id=1), owner TEXT NOT NULL, generation TEXT NOT NULL, payload BLOB NOT NULL, digest TEXT NOT NULL)";

/// This store uses single-database transactions. A rollback journal that names
/// a super-journal can make SQLite open or delete files outside the managed family.
/// Reject the reference without resolving it, for both live and copied databases.
fn refuse_external_journal(path: &Path) -> Result<()> {
    let journal = files::family_member(path, "-journal");
    if !files::exists(&journal)? {
        return Ok(());
    }
    let mut file = files::open_regular(&journal)?;
    if file.metadata()?.len() < 16 {
        return Ok(());
    }
    file.seek(SeekFrom::End(-16))?;
    let mut footer = [0; 16];
    file.read_exact(&mut footer)?;
    if footer[8..] == [0xd9, 0xd5, 0x05, 0xf9, 0x20, 0xa1, 0x63, 0xd7]
        && u32::from_be_bytes(footer[..4].try_into().unwrap()) != 0
    {
        return Err(ErrorKind::Damaged.into());
    }
    Ok(())
}

fn open(path: &Path, write: bool) -> Result<Connection> {
    files::regular(path)?;
    files::check_raw_family_size(path)?;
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
    Ok(connection)
}
fn read(connection: &Connection, options: &Options) -> Result<Record> {
    if connection.query_row("PRAGMA user_version", [], |r| r.get::<_, i64>(0))? != 1 {
        return Err(ErrorKind::UnsupportedVersion.into());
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
        return Err(ErrorKind::Damaged.into());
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
    let mut rows = statement.query(params![options.owner, options.max_payload_bytes as i64])?;
    let row = rows.next()?.ok_or(ErrorKind::Damaged)?;
    match row.get::<_, Option<bool>>(0)? {
        Some(true) => {}
        Some(false) => return Err(ErrorKind::OwnerMismatch.into()),
        None => return Err(ErrorKind::Damaged.into()),
    }
    let (nonce, checksum): (String, String) = (row.get(1)?, row.get(2)?);
    if Uuid::parse_str(&nonce).is_err() {
        return Err(ErrorKind::Damaged.into());
    }
    let ValueRef::Blob(payload) = row.get_ref(3)? else {
        return Err(ErrorKind::Damaged.into());
    };
    if payload_checksum(payload) != checksum {
        return Err(ErrorKind::Damaged.into());
    }
    Ok(Record {
        generation: Generation::new(&options.owner, &nonce, &checksum),
        payload: payload.to_vec(),
        nonce,
        checksum,
    })
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) enum Access {
    VerifiedReadOnly,
    /// Let SQLite replay a journal or WAL, which may consume the copied sidecars.
    Recover,
}

/// Read a private copy of the store file and its sidecars, so SQLite never touches the originals.
pub(crate) fn read_captured(
    path: &Path,
    options: &Options,
    expected_revision: Option<[u8; 32]>,
) -> Result<(Record, std::fs::Metadata)> {
    let workspace = tempfile::Builder::new()
        .prefix("configuration-legacy-")
        .tempdir()?;
    let metadata =
        files::copy_family_into(path, workspace.path(), false)?.ok_or(ErrorKind::Damaged)?;
    let copy = workspace.path().join(path.file_name().unwrap());
    // Fingerprint the copy before SQLite recovery can change it.
    let revision = files::family_fingerprint(&copy)?;
    if expected_revision.is_some_and(|expected| expected != revision) {
        return Err(ErrorKind::Busy.into());
    }
    let record = read_copy(&copy, options, Access::Recover);
    files::require_family_revision(path, revision)?;
    Ok((record?, metadata))
}

/// Read a disposable copy of a store file.
pub(crate) fn read_copy(path: &Path, options: &Options, access: Access) -> Result<Record> {
    let mut connection = open(path, access == Access::Recover)?;
    let transaction = connection.transaction()?;
    let status: String = transaction.query_row("PRAGMA integrity_check", [], |row| row.get(0))?;
    if status != "ok" {
        return Err(ErrorKind::Damaged.into());
    }
    let record = read(&transaction, options)?;
    transaction.commit()?;
    Ok(record)
}

impl From<rusqlite::Error> for Error {
    fn from(error: rusqlite::Error) -> Self {
        use rusqlite::ErrorCode as Code;
        let kind = match (&error, error.sqlite_error_code()) {
            (
                rusqlite::Error::InvalidColumnType(..)
                | rusqlite::Error::IntegralValueOutOfRange(..)
                | rusqlite::Error::FromSqlConversionFailure(..)
                | rusqlite::Error::Utf8Error(..)
                | rusqlite::Error::QueryReturnedNoRows,
                _,
            )
            | (_, Some(Code::DatabaseCorrupt | Code::NotADatabase)) => ErrorKind::Damaged,
            (_, Some(Code::DatabaseBusy | Code::DatabaseLocked)) => ErrorKind::Busy,
            _ => ErrorKind::Io,
        };
        Self::with_source(kind, error)
    }
}
