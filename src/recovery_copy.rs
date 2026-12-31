use crate::{
    ErrorKind, MAX_PAYLOAD_BYTES, Result, files,
    format::{read_exact, require_eof, verify_parts},
};
use sha2::{Digest, Sha256};
use std::{io::Read, path::Path, time::SystemTime};
use tempfile::TempPath;

// Magic, little-endian u32 version, little-endian u64 payload length, checksum, payload.
const MAGIC: &[u8; 8] = b"NVCSCOPY";
const VERSION: u32 = 1;
const PREFIX_BYTES: usize = 20;
const HEADER_BYTES: usize = PREFIX_BYTES + 32;
const INVALID: ErrorKind = ErrorKind::InvalidRecoveryCopy;

/// A payload read from a file made by [`RecoveryDestination`](crate::RecoveryDestination).
///
/// The file carries a checksum, not a signature, and says nothing about its owner. Validate the
/// payload before use.
#[derive(Clone, Debug, PartialEq, Eq)]
#[non_exhaustive]
pub struct RecoveryCopy {
    /// The exact bytes that were exported.
    pub payload: Vec<u8>,
    /// When the file was last written.
    pub modified_at: SystemTime,
}

impl RecoveryCopy {
    /// Read and verify the copy at an absolute path, up to `max_payload_bytes`.
    pub fn read(path: &Path, max_payload_bytes: usize) -> Result<Self> {
        if !files::valid_absolute_path(path) {
            return Err(ErrorKind::InvalidInput.into());
        }
        check_payload_size(0, max_payload_bytes)?;
        let mut file = files::open_regular(path).map_err(|error| match error.kind() {
            ErrorKind::Damaged => INVALID.into(),
            _ => error,
        })?;
        let metadata = file.metadata()?;
        let (header, length) = read_header(&mut file, max_payload_bytes)?;
        // The claimed length is untrusted, so let the file size bound the allocation.
        let available = metadata.len().saturating_sub(HEADER_BYTES as u64);
        let mut payload = Vec::with_capacity(available.min(length as u64) as usize);
        (&mut file).take(length as u64).read_to_end(&mut payload)?;
        if payload.len() != length {
            return Err(INVALID.into());
        }
        require_eof(&mut file, INVALID)?;
        if checksum(&header[..PREFIX_BYTES], &payload) != header[PREFIX_BYTES..] {
            return Err(INVALID.into());
        }
        Ok(Self {
            payload,
            modified_at: metadata.modified()?,
        })
    }
}

pub(crate) fn check_payload_size(length: usize, max_payload_bytes: usize) -> Result<()> {
    if !(1..=MAX_PAYLOAD_BYTES).contains(&max_payload_bytes) || length > max_payload_bytes {
        return Err(ErrorKind::InvalidInput.into());
    }
    Ok(())
}

/// Write a synced copy into `directory` and read it back.
pub(crate) fn stage(directory: &Path, payload: &[u8]) -> Result<TempPath> {
    let header = header(payload);
    let parts = [header.as_slice(), payload];
    let staged = files::stage_parts(
        directory,
        tempfile::Builder::new().prefix("configuration-recovery-"),
        &parts,
    )?;
    let mut written = files::open_regular(staged.path())?;
    verify_parts(&mut written, &parts, INVALID, None)?;
    Ok(staged.into_temp_path())
}

fn header(payload: &[u8]) -> [u8; HEADER_BYTES] {
    let mut header = [0; HEADER_BYTES];
    header[..8].copy_from_slice(MAGIC);
    header[8..12].copy_from_slice(&VERSION.to_le_bytes());
    header[12..PREFIX_BYTES].copy_from_slice(&(payload.len() as u64).to_le_bytes());
    let checksum = checksum(&header[..PREFIX_BYTES], payload);
    header[PREFIX_BYTES..].copy_from_slice(&checksum);
    header
}

fn read_header(
    file: &mut impl Read,
    max_payload_bytes: usize,
) -> Result<([u8; HEADER_BYTES], usize)> {
    let mut header = [0; HEADER_BYTES];
    read_exact(file, &mut header, INVALID)?;
    if &header[..8] != MAGIC {
        return Err(INVALID.into());
    }
    if u32::from_le_bytes(header[8..12].try_into().unwrap()) != VERSION {
        return Err(ErrorKind::UnsupportedVersion.into());
    }
    let length = u64::from_le_bytes(header[12..PREFIX_BYTES].try_into().unwrap());
    if length > max_payload_bytes as u64 {
        return Err(INVALID.into());
    }
    Ok((header, length as usize))
}

fn checksum(prefix: &[u8], payload: &[u8]) -> [u8; 32] {
    let mut hash = Sha256::new();
    hash.update(b"configuration-storage-recovery-copy-v1\0");
    hash.update(prefix);
    hash.update(payload);
    hash.finalize().into()
}
