//! Portable, integrity-checked copies of opaque host bytes, independent of a store root.
mod destination;

pub use destination::RecoveryDestination;

use crate::{ErrorCode, Failure, MAXIMUM_PAYLOAD_BYTES, digest_hex, filesystem, record};
use sha2::{Digest, Sha256};
use std::{
    io::{self, Read},
    path::{Path, PathBuf},
};

const MAGIC: &[u8; 8] = b"NVCSCOPY";
const VERSION: u32 = 1;
const PREFIX_BYTES: usize = 20;
const HEADER_BYTES: usize = PREFIX_BYTES + 32;
const INVALID: ErrorCode = ErrorCode::InvalidRecoveryCopy;

/// Verified bytes and file information. The digest checks integrity, not authenticity.
#[derive(Clone, Debug, PartialEq)]
pub struct RecoveryCopy {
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
    Failure::new(INVALID)
}
fn digest(prefix: &[u8], payload: &[u8]) -> [u8; 32] {
    let mut hash = Sha256::new();
    hash.update(b"configuration-storage-recovery-copy-v1\0");
    hash.update(prefix);
    hash.update(payload);
    hash.finalize().into()
}

fn read_header(
    file: &mut impl Read,
    maximum: usize,
) -> Result<([u8; HEADER_BYTES], usize), Failure> {
    let mut header = [0; HEADER_BYTES];
    record::read_exact(file, &mut header, INVALID)?;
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
    record::verify_parts(&mut file, &[payload], INVALID, None)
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
    record::require_eof(&mut file, INVALID)?;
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

fn valid_recovery_file_path(path: &Path) -> bool {
    // Path components discard trailing separators and '/.'.
    let bytes = path.as_os_str().as_encoded_bytes();
    filesystem::valid_absolute_path(path)
        && path.file_name().is_some()
        && !bytes.ends_with(b"/")
        && !bytes.ends_with(b"/.")
        && !(cfg!(windows) && (bytes.ends_with(b"\\") || bytes.ends_with(b"\\.")))
}

fn validate_copy_payload(payload: &[u8], maximum: usize) -> Result<(), Failure> {
    if !(1..=MAXIMUM_PAYLOAD_BYTES).contains(&maximum) || payload.len() > maximum {
        return Err(Failure::new(ErrorCode::InvalidConfiguration));
    }
    Ok(())
}

fn recovery_copy_destination(path: &Path) -> Result<(PathBuf, PathBuf), Failure> {
    if !valid_recovery_file_path(path) {
        return Err(Failure::new(ErrorCode::InvalidConfiguration));
    }
    let parent = path
        .parent()
        .ok_or_else(|| Failure::new(ErrorCode::InvalidConfiguration))?;
    #[cfg(unix)]
    let (parent, path) = {
        let name = path
            .file_name()
            .ok_or_else(|| Failure::new(ErrorCode::InvalidConfiguration))?;
        // Stage and publish through the same resolved parent without
        // following the selected final file component.
        let parent = parent.canonicalize()?;
        let path = parent.join(name);
        (parent, path)
    };
    #[cfg(not(unix))]
    let (parent, path) = (parent.to_path_buf(), path.to_path_buf());
    filesystem::existing_directory(&parent)?;
    Ok((parent, path))
}

fn stage_recovery_copy(
    directory: &Path,
    payload: &[u8],
    maximum: usize,
) -> Result<tempfile::TempPath, Failure> {
    let header = copy_header(payload);
    let staged = filesystem::stage_parts(
        directory,
        tempfile::Builder::new().prefix("configuration-recovery-"),
        &[&header, payload],
    )?;
    let mut verification = filesystem::open_regular(staged.path())?;
    verify_staged_copy(&mut verification, maximum, &header, payload)?;
    filesystem::modification_time(&verification.metadata()?)?;
    Ok(staged.into_temp_path())
}

/// Atomically writes and syncs an explicitly selected regular file. Existing bytes
/// are replaced only after the staged copy verifies. The parent must already exist;
/// on Unix its aliases are resolved before staging without resolving the final file.
/// The host must keep destinations outside its live managed configuration directory.
pub fn write_recovery_copy(path: &Path, payload: &[u8], maximum: usize) -> Result<(), Failure> {
    validate_copy_payload(payload, maximum)?;
    let (parent, path) = recovery_copy_destination(path)?;
    write_verified_copy(&parent, &path, payload, maximum, || Ok(()))
}

fn write_verified_copy<E>(
    parent: &Path,
    path: &Path,
    payload: &[u8],
    maximum: usize,
    before_publish: impl FnOnce() -> Result<(), E>,
) -> Result<(), E>
where
    E: From<Failure>,
{
    if filesystem::exists(path)? {
        filesystem::regular(path)?;
    }
    let staged = stage_recovery_copy(parent, payload, maximum)?;
    before_publish()?;
    filesystem::atomic_replace(&staged, path)?;
    Ok(())
}

/// Publishes and syncs a verified copy without replacing an existing entry.
/// The host must keep destinations outside its live managed configuration directory.
/// The parent must already exist. On Unix its aliases are resolved before staging.
/// Runs the host check after staging and verification, immediately before publication.
/// A check failure discards the staged copy. An existing destination is reported
/// through `io::ErrorKind::AlreadyExists`.
pub fn create_recovery_copy<E>(
    path: &Path,
    payload: &[u8],
    maximum: usize,
    before_publish: impl FnOnce() -> Result<(), E>,
) -> Result<(), E>
where
    E: From<Failure> + From<io::Error>,
{
    validate_copy_payload(payload, maximum)?;
    let (parent, path) = recovery_copy_destination(path)?;
    create_verified_copy(&parent, &path, payload, maximum, before_publish)
}

fn create_verified_copy<E>(
    parent: &Path,
    path: &Path,
    payload: &[u8],
    maximum: usize,
    before_publish: impl FnOnce() -> Result<(), E>,
) -> Result<(), E>
where
    E: From<Failure> + From<io::Error>,
{
    let mut staging = tempfile::Builder::new();
    staging.prefix(".configuration-recovery-");
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        staging.permissions(std::fs::Permissions::from_mode(0o700));
    }
    let staging = staging.tempdir_in(parent)?;
    let staged = stage_recovery_copy(staging.path(), payload, maximum)?;
    before_publish()?;
    filesystem::persist_new(staged, path)?;
    drop(staging);
    filesystem::sync_directory(parent)?;
    Ok(())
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
