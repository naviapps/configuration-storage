//! Portable, integrity-checked copies of opaque host bytes, independent of a store root.
use crate::{ErrorCode, Failure, MAXIMUM_PAYLOAD_BYTES, digest_hex, filesystem};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::{
    io::{Read, Write},
    path::Path,
};

const MAGIC: &[u8; 8] = b"NVCSCOPY";
const VERSION: u32 = 1;
const PREFIX_BYTES: usize = 20;
const HEADER_BYTES: usize = PREFIX_BYTES + 32;

/// Verified bytes and file information. The digest checks integrity, not authenticity.
#[derive(Clone, Debug, PartialEq, Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct RecoveryCopy {
    #[serde(with = "crate::bytes")]
    pub payload: Vec<u8>,
    pub digest: String,
    pub modified_at: f64,
}

/// Validates a recovery-copy path and payload limit without reading or changing the filesystem.
/// Adapters can reject configuration before allocating or decoding caller payload bytes.
pub fn validate_recovery_copy_configuration(path: &Path, maximum: usize) -> Result<(), Failure> {
    if !filesystem::valid_absolute_path(path) || !(1..=MAXIMUM_PAYLOAD_BYTES).contains(&maximum) {
        return Err(Failure::new(ErrorCode::InvalidConfiguration));
    }
    Ok(())
}
fn invalid() -> Failure {
    Failure::new(ErrorCode::InvalidRecoveryCopy)
}
fn digest(prefix: &[u8], payload: &[u8]) -> [u8; 32] {
    let mut hash = Sha256::new();
    hash.update(b"configuration-storage-recovery-copy-v1\0");
    hash.update(prefix);
    hash.update(payload);
    hash.finalize().into()
}

fn read_exact(file: &mut impl Read, bytes: &mut [u8]) -> Result<(), Failure> {
    file.read_exact(bytes).map_err(|error| {
        if error.kind() == std::io::ErrorKind::UnexpectedEof {
            invalid()
        } else {
            error.into()
        }
    })
}

fn require_eof(file: &mut impl Read) -> Result<(), Failure> {
    match file.read_exact(&mut [0]) {
        Err(error) if error.kind() == std::io::ErrorKind::UnexpectedEof => Ok(()),
        Err(error) => Err(error.into()),
        Ok(()) => Err(invalid()),
    }
}

fn read_header(
    file: &mut impl Read,
    maximum: usize,
) -> Result<([u8; HEADER_BYTES], usize), Failure> {
    let mut header = [0; HEADER_BYTES];
    read_exact(file, &mut header)?;
    if &header[..8] != MAGIC {
        return Err(invalid());
    }
    let version = u32::from_le_bytes(header[8..12].try_into().unwrap());
    if version != VERSION {
        return Err(Failure::new(ErrorCode::UnsupportedRecoveryVersion));
    }
    let length = u64::from_le_bytes(header[12..20].try_into().unwrap());
    if length > maximum as u64 {
        return Err(invalid());
    }
    let length = usize::try_from(length).map_err(|_| invalid())?;
    Ok((header, length))
}

fn copy_header(payload: &[u8]) -> [u8; HEADER_BYTES] {
    let mut header = [0; HEADER_BYTES];
    header[..8].copy_from_slice(MAGIC);
    header[8..12].copy_from_slice(&VERSION.to_le_bytes());
    header[12..PREFIX_BYTES].copy_from_slice(&(payload.len() as u64).to_le_bytes());
    let checksum = digest(&header[..PREFIX_BYTES], payload);
    header[PREFIX_BYTES..].copy_from_slice(&checksum);
    header
}

fn verify_staged_copy(
    mut file: impl Read,
    maximum: usize,
    expected_header: &[u8; HEADER_BYTES],
    payload: &[u8],
) -> Result<(), Failure> {
    let (header, _) = read_header(&mut file, maximum)?;
    if header != *expected_header {
        return Err(invalid());
    }
    // Exact comparison covers the checksum and payload without allocating or hashing a second copy.
    let mut buffer = [0; 64 * 1024];
    for expected in payload.chunks(buffer.len()) {
        let bytes = &mut buffer[..expected.len()];
        read_exact(&mut file, bytes)?;
        if bytes != expected {
            return Err(invalid());
        }
    }
    require_eof(&mut file)
}

/// Reads a bounded regular file without opening, creating or changing any store.
/// Hosts must validate the returned opaque payload before offering restoration.
pub fn read_recovery_copy(path: &Path, maximum: usize) -> Result<RecoveryCopy, Failure> {
    validate_recovery_copy_configuration(path, maximum)?;
    let mut file = filesystem::open_regular(path)?;
    let (header, length) = read_header(&mut file, maximum)?;
    // Use the actual file length as an allocation hint. A short malformed
    // copy cannot claim a large allocation, and the reads still decide validity.
    let capacity = file.metadata().map_or(length.min(64 * 1024), |metadata| {
        (metadata.len().saturating_sub(HEADER_BYTES as u64)).min(length as u64) as usize
    });
    let mut payload = Vec::with_capacity(capacity);
    (&mut file).take(length as u64).read_to_end(&mut payload)?;
    if payload.len() != length {
        return Err(invalid());
    }
    require_eof(&mut file)?;
    let actual = digest(&header[..PREFIX_BYTES], &payload);
    if actual.as_slice() != &header[PREFIX_BYTES..] {
        return Err(invalid());
    }
    let modified_at = filesystem::modification_time(&file.metadata()?)?;
    Ok(RecoveryCopy {
        payload,
        digest: digest_hex(actual),
        modified_at,
    })
}

/// Atomically writes and syncs an explicitly selected regular file. Existing bytes
/// are replaced only after the staged copy verifies. The parent must already exist;
/// on Unix its aliases are resolved before staging without resolving the final file.
/// The host must keep destinations outside its live managed configuration directory.
pub fn write_recovery_copy(path: &Path, payload: &[u8], maximum: usize) -> Result<(), Failure> {
    validate_recovery_copy_configuration(path, maximum)?;
    if payload.len() > maximum {
        return Err(Failure::new(ErrorCode::InvalidConfiguration));
    }
    let parent = path
        .parent()
        .ok_or_else(|| Failure::new(ErrorCode::InvalidConfiguration))?;
    #[cfg(unix)]
    let (resolved_parent, resolved_path) = {
        // Path components discard trailing separators and '/.'. Keep such
        // directory spellings from becoming writes to a different file path.
        let bytes = path.as_os_str().as_encoded_bytes();
        if bytes.ends_with(b"/") || bytes.ends_with(b"/.") {
            return Err(Failure::new(ErrorCode::InvalidConfiguration));
        }
        let name = path
            .file_name()
            .ok_or_else(|| Failure::new(ErrorCode::InvalidConfiguration))?;
        // Stage and replace through the same resolved parent, without
        // following or rewriting the selected final file component.
        let parent = parent.canonicalize()?;
        let path = parent.join(name);
        (parent, path)
    };
    #[cfg(unix)]
    let (parent, path) = (resolved_parent.as_path(), resolved_path.as_path());
    filesystem::existing_directory(parent)?;
    if filesystem::exists(path)? {
        filesystem::regular(path)?;
    }
    let header = copy_header(payload);
    let mut staged = tempfile::Builder::new()
        .prefix("configuration-recovery-")
        .make_in(parent, filesystem::private_new_file)?;
    staged.write_all(&header)?;
    staged.write_all(payload)?;
    staged.as_file().sync_all()?;
    let mut verification = filesystem::open_regular(staged.path())?;
    verify_staged_copy(&mut verification, maximum, &header, payload)?;
    filesystem::modification_time(&verification.metadata()?)?;
    drop(verification);
    filesystem::atomic_replace(staged.path(), path)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn verifies_all_staged_copy_bytes() {
        let payload = vec![42; 64 * 1024 + 1];
        let header = copy_header(&payload);
        let mut staged = [header.as_slice(), &payload].concat();
        let verify = |bytes: &[u8]| verify_staged_copy(bytes, payload.len(), &header, &payload);

        assert!(verify(&staged).is_ok());
        for position in [PREFIX_BYTES, HEADER_BYTES, staged.len() - 1] {
            staged[position] ^= 1;
            assert_eq!(
                verify(&staged).unwrap_err().code,
                ErrorCode::InvalidRecoveryCopy
            );
            staged[position] ^= 1;
        }
        assert_eq!(
            verify(&staged[..staged.len() - 1]).unwrap_err().code,
            ErrorCode::InvalidRecoveryCopy
        );
        staged.push(0);
        assert_eq!(
            verify(&staged).unwrap_err().code,
            ErrorCode::InvalidRecoveryCopy
        );
        staged.pop();
        staged[8..12].copy_from_slice(&(VERSION + 1).to_le_bytes());
        assert_eq!(
            verify(&staged).unwrap_err().code,
            ErrorCode::UnsupportedRecoveryVersion
        );
    }
}
