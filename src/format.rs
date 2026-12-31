//! The native snapshot file: a checksummed header followed by the payload.

use crate::{
    Error, ErrorKind, Generation, Options, Result, Snapshot, files,
    snapshot::{Record, hex, payload_checksum},
};
use sha2::{Digest, Sha256};
use std::{
    fs::{File, Metadata},
    io::{self, Read},
    ops::Range,
    path::Path,
};
use tempfile::TempPath;
use uuid::Uuid;

const MAGIC: &[u8; 8] = b"NVCSNAP\0";
const VERSION: u32 = 1;
const PREFIX_BYTES: usize = 12;
const LENGTH: Range<usize> = 12..20;
const OWNER: Range<usize> = 20..52;
const CHECKSUM: Range<usize> = 52..116;
const NONCE_LENGTH: usize = 116;
const HEADER_BYTES: usize = NONCE_LENGTH + 1;
const MAX_NONCE_BYTES: usize = 45;
const INVALID: ErrorKind = ErrorKind::Damaged;

fn invalid() -> Error {
    INVALID.into()
}

fn owner_digest(owner: &str) -> [u8; 32] {
    let mut hash = Sha256::new();
    hash.update(b"configuration-storage-native-owner-v1\0");
    hash.update(owner.as_bytes());
    hash.finalize().into()
}

fn header_digest(header: &[u8; HEADER_BYTES], nonce: &[u8]) -> [u8; 32] {
    let mut hash = Sha256::new();
    hash.update(b"configuration-storage-native-header-v1\0");
    hash.update(header);
    hash.update(nonce);
    hash.finalize().into()
}

fn payload_limit(options: &Options) -> usize {
    options.max_payload_bytes.min(crate::MAX_PAYLOAD_BYTES)
}

fn valid_nonce(nonce: &str) -> bool {
    nonce.len() <= MAX_NONCE_BYTES && Uuid::parse_str(nonce).is_ok()
}

pub(crate) fn read(path: &Path, options: &Options) -> Result<Record> {
    Ok(read_with_metadata(path, options)?.0)
}

pub(crate) fn read_with_metadata(path: &Path, options: &Options) -> Result<(Record, Metadata)> {
    read_record(path, options, |file, length, _| read_payload(file, length))
}

pub(crate) fn read_if_changed(
    path: &Path,
    options: &Options,
    known: &Generation,
) -> Result<Option<Snapshot>> {
    let (record, _) = read_record(path, options, |file, length, generation| {
        if generation == known {
            let (_, digest) = stream_payload(file, length, None)?;
            Ok((None, digest))
        } else {
            let (payload, digest) = read_payload(file, length)?;
            Ok((Some(payload), digest))
        }
    })?;
    Ok(record.payload.map(|payload| Snapshot {
        generation: record.generation,
        payload,
    }))
}

/// Verify the complete record without retaining bytes the caller will not use.
pub(crate) fn read_generation(path: &Path, options: &Options) -> Result<Generation> {
    Ok(read_generation_comparing(path, options, None)?.0)
}

/// Check for exact payload equality while verifying the complete record.
pub(crate) fn read_generation_comparing(
    path: &Path,
    options: &Options,
    expected_payload: Option<&[u8]>,
) -> Result<(Generation, bool)> {
    let (record, _) = read_record(path, options, |file, length, _| {
        stream_payload(file, length, expected_payload)
    })?;
    Ok((record.generation, record.payload))
}

fn read_payload(file: &mut File, length: usize) -> Result<(Vec<u8>, [u8; 32])> {
    let mut payload = vec![0; length];
    read_exact(file, &mut payload, INVALID)?;
    let digest = Sha256::digest(&payload).into();
    Ok((payload, digest))
}

fn stream_payload(
    file: &mut File,
    mut length: usize,
    expected_payload: Option<&[u8]>,
) -> Result<(bool, [u8; 32])> {
    let mut digest = Sha256::new();
    let mut buffer = [0; 64 * 1024];
    let mut matching = expected_payload.filter(|payload| payload.len() == length);
    while length != 0 {
        let count = length.min(buffer.len());
        let chunk = &mut buffer[..count];
        read_exact(file, chunk, INVALID)?;
        matching = matching.and_then(|remaining| remaining.strip_prefix(&*chunk));
        digest.update(chunk);
        length -= count;
    }
    Ok((matching.is_some(), digest.finalize().into()))
}

fn read_record<Payload>(
    path: &Path,
    options: &Options,
    read_payload: impl FnOnce(&mut File, usize, &Generation) -> Result<(Payload, [u8; 32])>,
) -> Result<(Record<Payload>, Metadata)> {
    let mut file = files::open_regular(path)?;
    let mut header = [0; HEADER_BYTES];
    read_exact(&mut file, &mut header[..PREFIX_BYTES], INVALID)?;
    if &header[..MAGIC.len()] != MAGIC {
        return Err(invalid());
    }
    if u32::from_le_bytes(header[MAGIC.len()..PREFIX_BYTES].try_into().unwrap()) != VERSION {
        return Err(ErrorKind::UnsupportedVersion.into());
    }
    read_exact(&mut file, &mut header[PREFIX_BYTES..], INVALID)?;

    let length = u64::from_le_bytes(header[LENGTH].try_into().unwrap());
    let nonce_length = usize::from(header[NONCE_LENGTH]);
    let mut nonce_bytes = [0; MAX_NONCE_BYTES];
    let nonce_bytes = nonce_bytes.get_mut(..nonce_length).ok_or_else(invalid)?;
    read_exact(&mut file, nonce_bytes, INVALID)?;
    let mut expected_header_digest = [0; 32];
    read_exact(&mut file, &mut expected_header_digest, INVALID)?;
    if header_digest(&header, nonce_bytes) != expected_header_digest {
        return Err(invalid());
    }
    if header[OWNER] != owner_digest(&options.owner) {
        return Err(ErrorKind::OwnerMismatch.into());
    }
    let nonce = std::str::from_utf8(nonce_bytes).map_err(|_| invalid())?;
    if !valid_nonce(nonce) || length > payload_limit(options) as u64 {
        return Err(invalid());
    }
    let metadata = file.metadata()?;
    let header_length = HEADER_BYTES + nonce_length + expected_header_digest.len();
    if metadata.len() != header_length as u64 + length {
        return Err(invalid());
    }
    // The header can guide buffering. The generation is trustworthy only once
    // the complete payload has been verified against the header's checksum.
    let generation = Generation::new(&options.owner, nonce, &header[CHECKSUM]);
    let (payload, digest) = read_payload(&mut file, length as usize, &generation)?;
    require_eof(&mut file, INVALID)?;
    let checksum = hex(digest);
    if &header[CHECKSUM] != checksum.as_bytes() {
        return Err(invalid());
    }
    Ok((
        Record {
            generation,
            payload,
            nonce: nonce.to_owned(),
            checksum,
        },
        metadata,
    ))
}

/// Stage a new editing generation for the caller to publish under its store lease.
pub(crate) fn stage_new(
    directory: &Path,
    options: &Options,
    payload: &[u8],
    digest: Option<&mut Sha256>,
) -> Result<(TempPath, Generation)> {
    if payload.len() > payload_limit(options) {
        return Err(ErrorKind::InvalidInput.into());
    }
    let nonce = Uuid::new_v4().to_string();
    let checksum = payload_checksum(payload);
    let generation = Generation::new(&options.owner, &nonce, &checksum);
    let temporary = stage(directory, options, &nonce, &checksum, payload, digest)?;
    Ok((temporary, generation))
}

/// Stage the same verified generation and bytes for a checkpoint.
pub(crate) fn stage_copy(
    directory: &Path,
    options: &Options,
    source: &Record,
    digest: Option<&mut Sha256>,
) -> Result<TempPath> {
    if source.payload.len() > payload_limit(options)
        || !valid_nonce(&source.nonce)
        || source.checksum.len() != CHECKSUM.len()
        || source.generation != Generation::new(&options.owner, &source.nonce, &source.checksum)
    {
        return Err(invalid());
    }
    stage(
        directory,
        options,
        &source.nonce,
        &source.checksum,
        &source.payload,
        digest,
    )
}

fn stage(
    directory: &Path,
    options: &Options,
    nonce: &str,
    checksum: &str,
    payload: &[u8],
    digest: Option<&mut Sha256>,
) -> Result<TempPath> {
    files::existing_directory(directory)?;
    let mut header = [0; HEADER_BYTES];
    header[..MAGIC.len()].copy_from_slice(MAGIC);
    header[MAGIC.len()..PREFIX_BYTES].copy_from_slice(&VERSION.to_le_bytes());
    header[LENGTH].copy_from_slice(&(payload.len() as u64).to_le_bytes());
    header[OWNER].copy_from_slice(&owner_digest(&options.owner));
    header[CHECKSUM].copy_from_slice(checksum.as_bytes());
    header[NONCE_LENGTH] = nonce.len() as u8;
    let integrity = header_digest(&header, nonce.as_bytes());
    let parts = [header.as_slice(), nonce.as_bytes(), &integrity, payload];
    let mut builder = tempfile::Builder::new();
    builder
        .prefix(files::GENERATION_STAGE_DATABASE_PREFIX)
        .rand_bytes(files::GENERATION_STAGE_RANDOM_LENGTH);
    let staged = files::stage_parts(directory, &builder, &parts)?;
    verify_parts(
        &mut files::open_regular(staged.path())?,
        &parts,
        INVALID,
        digest,
    )?;
    Ok(staged.into_temp_path())
}

fn is_eof(error: &io::Error) -> bool {
    error.kind() == io::ErrorKind::UnexpectedEof
}

pub(crate) fn read_exact(
    input: &mut impl Read,
    bytes: &mut [u8],
    invalid: ErrorKind,
) -> Result<()> {
    input.read_exact(bytes).map_err(|error| {
        if is_eof(&error) {
            invalid.into()
        } else {
            error.into()
        }
    })
}

pub(crate) fn require_eof(input: &mut impl Read, invalid: ErrorKind) -> Result<()> {
    match input.read_exact(&mut [0]) {
        Err(error) if is_eof(&error) => Ok(()),
        Err(error) => Err(error.into()),
        Ok(()) => Err(invalid.into()),
    }
}

/// Compare written bytes with their source in small chunks and optionally hash what was read.
pub(crate) fn verify_parts(
    input: &mut impl Read,
    parts: &[&[u8]],
    invalid: ErrorKind,
    mut digest: Option<&mut Sha256>,
) -> Result<()> {
    let mut buffer = [0; 64 * 1024];
    for part in parts {
        for expected in part.chunks(buffer.len()) {
            let actual = &mut buffer[..expected.len()];
            read_exact(input, actual, invalid)?;
            if actual != expected {
                return Err(invalid.into());
            }
            if let Some(digest) = &mut digest {
                digest.update(actual);
            }
        }
    }
    require_eof(input, invalid)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;

    fn options(directory: &Path) -> Options {
        Options {
            directory: directory.to_owned(),
            owner: "example.native-store".into(),
            max_payload_bytes: 128 * 1024,
        }
    }

    fn error(path: &Path, options: &Options) -> ErrorKind {
        let kind = read(path, options).err().unwrap().kind();
        assert_eq!(read_generation(path, options).unwrap_err().kind(), kind);
        kind
    }

    #[test]
    fn round_trips_empty_and_opaque_multichunk_payloads() {
        let directory = tempfile::tempdir().unwrap();
        let options = options(directory.path());
        let mut binary = vec![0xff; 64 * 1024 + 1];
        binary[3] = 0;
        for payload in [&[][..], &binary] {
            let mut digest = Sha256::new();
            let (path, generation) =
                stage_new(directory.path(), &options, payload, Some(&mut digest)).unwrap();
            assert_eq!(
                files::file_digest(&path).unwrap(),
                Some(digest.finalize().into())
            );
            let (record, metadata) = read_with_metadata(&path, &options).unwrap();
            assert_eq!(record.generation, generation);
            assert_eq!(read_generation(&path, &options).unwrap(), generation);
            assert_eq!(record.payload, payload);
            assert_eq!(record.checksum, payload_checksum(payload));
            assert_eq!(
                metadata.len(),
                (HEADER_BYTES + record.nonce.len() + 32 + record.payload.len()) as u64
            );
            assert_eq!(
                metadata.modified().unwrap(),
                fs::metadata(&path).unwrap().modified().unwrap()
            );
        }
    }

    #[test]
    fn a_copy_preserves_the_exact_legacy_nonce_and_generation() {
        let directory = tempfile::tempdir().unwrap();
        let options = options(directory.path());
        let nonce = format!("urn:uuid:{}", Uuid::new_v4());
        let payload = b"payload".to_vec();
        let checksum = payload_checksum(&payload);
        let source = Record {
            generation: Generation::new(&options.owner, &nonce, &checksum),
            payload,
            nonce,
            checksum,
        };
        let mut digest = Sha256::new();
        let path = stage_copy(directory.path(), &options, &source, Some(&mut digest)).unwrap();
        assert_eq!(
            files::file_digest(&path).unwrap(),
            Some(digest.finalize().into())
        );
        let copy = read(&path, &options).unwrap();
        assert_eq!(copy.generation, source.generation);
        assert_eq!(read_generation(&path, &options).unwrap(), source.generation);
        assert_eq!(copy.payload, source.payload);
        assert_eq!(copy.nonce, source.nonce);
        assert_eq!(copy.checksum, source.checksum);
    }

    #[test]
    fn rejects_truncated_appended_and_corrupted_records() {
        let directory = tempfile::tempdir().unwrap();
        let options = options(directory.path());
        let payload = vec![0xff; 64 * 1024 + 1];
        let (path, _) = stage_new(directory.path(), &options, &payload, None).unwrap();
        let valid = fs::read(&path).unwrap();
        for mutation in [
            0,
            OWNER.start,
            CHECKSUM.start,
            HEADER_BYTES,
            valid.len() - 1,
        ] {
            let mut bytes = valid.clone();
            bytes[mutation] ^= 1;
            fs::write(&path, bytes).unwrap();
            assert_eq!(error(&path, &options), ErrorKind::Damaged);
        }
        for length in [0, PREFIX_BYTES, HEADER_BYTES, valid.len() - 1] {
            fs::write(&path, &valid[..length]).unwrap();
            assert_eq!(error(&path, &options), ErrorKind::Damaged);
        }
        let mut appended = valid;
        appended.push(0);
        fs::write(&path, appended).unwrap();
        assert_eq!(error(&path, &options), ErrorKind::Damaged);
    }

    #[test]
    fn distinguishes_future_version_foreign_owner_and_excess_payload() {
        let directory = tempfile::tempdir().unwrap();
        let options = options(directory.path());
        let (path, _) = stage_new(directory.path(), &options, b"payload", None).unwrap();
        let foreign = Options {
            owner: "example.foreign".into(),
            ..options.clone()
        };
        assert_eq!(error(&path, &foreign), ErrorKind::OwnerMismatch);
        let limited = Options {
            max_payload_bytes: 1,
            ..options.clone()
        };
        assert_eq!(error(&path, &limited), ErrorKind::Damaged);
        assert_eq!(
            stage_new(directory.path(), &limited, b"payload", None)
                .err()
                .unwrap()
                .kind(),
            ErrorKind::InvalidInput
        );

        let mut bytes = fs::read(&path).unwrap();
        bytes[MAGIC.len()..PREFIX_BYTES].copy_from_slice(&(VERSION + 1).to_le_bytes());
        fs::write(&path, &bytes[..PREFIX_BYTES]).unwrap();
        assert_eq!(error(&path, &options), ErrorKind::UnsupportedVersion);
    }

    #[cfg(unix)]
    #[test]
    fn refuses_a_final_record_symlink() {
        let directory = tempfile::tempdir().unwrap();
        let options = options(directory.path());
        let (path, _) = stage_new(directory.path(), &options, b"payload", None).unwrap();
        let link = directory.path().join("link");
        std::os::unix::fs::symlink(&*path, &link).unwrap();
        assert_eq!(error(&link, &options), ErrorKind::Damaged);
        assert_eq!(read(&path, &options).unwrap().payload, b"payload");
        let linked_directory = directory.path().join("linked-directory");
        std::os::unix::fs::symlink(directory.path(), &linked_directory).unwrap();
        assert_eq!(
            stage_new(&linked_directory, &options, b"payload", None)
                .err()
                .unwrap()
                .kind(),
            ErrorKind::Damaged
        );
    }
}
