//! Versioned store records for native reads and staged publication.

use crate::{
    Configuration, ErrorCode, Failure, MAXIMUM_PAYLOAD_BYTES, filesystem,
    snapshot::{VerifiedSnapshot, editing_generation, payload_digest},
};
use sha2::{Digest, Sha256};
use std::{
    fs::Metadata,
    io::{self, Read, Write},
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

fn invalid() -> Failure {
    Failure::new(ErrorCode::InvalidStoredData)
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

fn read_exact(input: &mut impl Read, bytes: &mut [u8]) -> Result<(), Failure> {
    input.read_exact(bytes).map_err(|error| {
        if error.kind() == io::ErrorKind::UnexpectedEof {
            invalid()
        } else {
            error.into()
        }
    })
}

fn require_eof(input: &mut impl Read) -> Result<(), Failure> {
    match input.read_exact(&mut [0]) {
        Err(error) if error.kind() == io::ErrorKind::UnexpectedEof => Ok(()),
        Err(error) => Err(error.into()),
        Ok(()) => Err(invalid()),
    }
}

fn payload_limit(configuration: &Configuration) -> usize {
    configuration
        .maximum_payload_bytes
        .min(MAXIMUM_PAYLOAD_BYTES)
}

fn valid_nonce(nonce: &str) -> bool {
    nonce.len() <= MAX_NONCE_BYTES && Uuid::parse_str(nonce).is_ok()
}

pub(crate) fn read(
    path: &Path,
    configuration: &Configuration,
) -> Result<VerifiedSnapshot, Failure> {
    Ok(read_with_metadata(path, configuration)?.0)
}

pub(crate) fn read_with_metadata(
    path: &Path,
    configuration: &Configuration,
) -> Result<(VerifiedSnapshot, Metadata), Failure> {
    let mut file = filesystem::open_regular(path)?;
    let mut header = [0; HEADER_BYTES];
    read_exact(&mut file, &mut header[..PREFIX_BYTES])?;
    if &header[..MAGIC.len()] != MAGIC {
        return Err(invalid());
    }
    if u32::from_le_bytes(header[MAGIC.len()..PREFIX_BYTES].try_into().unwrap()) != VERSION {
        return Err(Failure::new(ErrorCode::UnsupportedFormatVersion));
    }
    read_exact(&mut file, &mut header[PREFIX_BYTES..])?;

    let length = u64::from_le_bytes(header[LENGTH].try_into().unwrap());
    let nonce_length = usize::from(header[NONCE_LENGTH]);
    let mut nonce_bytes = [0; MAX_NONCE_BYTES];
    let nonce_bytes = nonce_bytes.get_mut(..nonce_length).ok_or_else(invalid)?;
    read_exact(&mut file, nonce_bytes)?;
    let mut expected_header_digest = [0; 32];
    read_exact(&mut file, &mut expected_header_digest)?;
    if header_digest(&header, nonce_bytes) != expected_header_digest {
        return Err(invalid());
    }
    if header[OWNER] != owner_digest(&configuration.owner) {
        return Err(Failure::new(ErrorCode::OwnerMismatch));
    }
    let nonce = std::str::from_utf8(nonce_bytes).map_err(|_| invalid())?;
    if !valid_nonce(nonce) || length > payload_limit(configuration) as u64 {
        return Err(invalid());
    }
    let metadata = file.metadata()?;
    let header_length = HEADER_BYTES + nonce_length + expected_header_digest.len();
    if metadata.len() != header_length as u64 + length {
        return Err(invalid());
    }
    let mut payload = vec![0; length as usize];
    read_exact(&mut file, &mut payload)?;
    require_eof(&mut file)?;
    let checksum = payload_digest(&payload);
    if &header[CHECKSUM] != checksum.as_bytes() {
        return Err(invalid());
    }
    Ok((
        VerifiedSnapshot {
            generation: editing_generation(&configuration.owner, nonce, &checksum),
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
    configuration: &Configuration,
    payload: &[u8],
) -> Result<(TempPath, String), Failure> {
    if payload.len() > payload_limit(configuration) {
        return Err(Failure::new(ErrorCode::InvalidConfiguration));
    }
    let nonce = Uuid::new_v4().to_string();
    let checksum = payload_digest(payload);
    let generation = editing_generation(&configuration.owner, &nonce, &checksum);
    let temporary = stage(directory, configuration, &nonce, &checksum, payload)?;
    Ok((temporary, generation))
}

/// Stage the same verified generation and bytes for a checkpoint.
pub(crate) fn stage_checkpoint(
    directory: &Path,
    configuration: &Configuration,
    source: &VerifiedSnapshot,
) -> Result<TempPath, Failure> {
    if source.payload.len() > payload_limit(configuration)
        || !valid_nonce(&source.nonce)
        || source.checksum.len() != CHECKSUM.len()
        || source.generation
            != editing_generation(&configuration.owner, &source.nonce, &source.checksum)
    {
        return Err(invalid());
    }
    stage(
        directory,
        configuration,
        &source.nonce,
        &source.checksum,
        &source.payload,
    )
}

fn stage(
    directory: &Path,
    configuration: &Configuration,
    nonce: &str,
    checksum: &str,
    payload: &[u8],
) -> Result<TempPath, Failure> {
    filesystem::existing_directory(directory)?;
    let mut header = [0; HEADER_BYTES];
    header[..MAGIC.len()].copy_from_slice(MAGIC);
    header[MAGIC.len()..PREFIX_BYTES].copy_from_slice(&VERSION.to_le_bytes());
    header[LENGTH].copy_from_slice(&(payload.len() as u64).to_le_bytes());
    header[OWNER].copy_from_slice(&owner_digest(&configuration.owner));
    header[CHECKSUM].copy_from_slice(checksum.as_bytes());
    header[NONCE_LENGTH] = nonce.len() as u8;
    let integrity = header_digest(&header, nonce.as_bytes());
    let parts = [header.as_slice(), nonce.as_bytes(), &integrity, payload];
    let mut staged = tempfile::Builder::new()
        .prefix(filesystem::GENERATION_STAGE_DATABASE_PREFIX)
        .rand_bytes(filesystem::GENERATION_STAGE_RANDOM_LENGTH)
        .make_in(directory, filesystem::private_new_file)?;
    for part in parts {
        staged.write_all(part)?;
    }
    staged.as_file().sync_all()?;
    verify_staged_contents(filesystem::open_regular(staged.path())?, parts)?;
    Ok(staged.into_temp_path())
}

fn verify_staged_contents(mut input: impl Read, parts: [&[u8]; 4]) -> Result<(), Failure> {
    let mut buffer = [0; 64 * 1024];
    for part in parts {
        for expected in part.chunks(buffer.len()) {
            let actual = &mut buffer[..expected.len()];
            read_exact(&mut input, actual)?;
            if actual != expected {
                return Err(invalid());
            }
        }
    }
    require_eof(&mut input)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;

    fn configuration(directory: &Path) -> Configuration {
        Configuration {
            directory: directory.to_owned(),
            owner: "example.native-store".into(),
            maximum_payload_bytes: 128 * 1024,
        }
    }

    fn error(path: &Path, configuration: &Configuration) -> ErrorCode {
        read(path, configuration).err().unwrap().code
    }

    #[test]
    fn round_trips_empty_and_opaque_multichunk_payloads() {
        let directory = tempfile::tempdir().unwrap();
        let configuration = configuration(directory.path());
        let mut binary = vec![0xff; 64 * 1024 + 1];
        binary[3] = 0;
        for payload in [&[][..], &binary] {
            let (path, generation) = stage_new(directory.path(), &configuration, payload).unwrap();
            let (record, metadata) = read_with_metadata(&path, &configuration).unwrap();
            assert_eq!(record.generation, generation);
            assert_eq!(record.payload, payload);
            assert_eq!(record.checksum, payload_digest(payload));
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
    fn checkpoint_preserves_the_exact_legacy_nonce_and_generation() {
        let directory = tempfile::tempdir().unwrap();
        let configuration = configuration(directory.path());
        let nonce = format!("urn:uuid:{}", Uuid::new_v4());
        let payload = b"checkpoint".to_vec();
        let checksum = payload_digest(&payload);
        let source = VerifiedSnapshot {
            generation: editing_generation(&configuration.owner, &nonce, &checksum),
            payload,
            nonce,
            checksum,
        };
        let path = stage_checkpoint(directory.path(), &configuration, &source).unwrap();
        let checkpoint = read(&path, &configuration).unwrap();
        assert_eq!(checkpoint.generation, source.generation);
        assert_eq!(checkpoint.payload, source.payload);
        assert_eq!(checkpoint.nonce, source.nonce);
        assert_eq!(checkpoint.checksum, source.checksum);
    }

    #[test]
    fn rejects_truncated_appended_and_corrupted_records() {
        let directory = tempfile::tempdir().unwrap();
        let configuration = configuration(directory.path());
        let (path, _) = stage_new(directory.path(), &configuration, b"payload").unwrap();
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
            assert_eq!(error(&path, &configuration), ErrorCode::InvalidStoredData);
        }
        for length in [0, PREFIX_BYTES, HEADER_BYTES, valid.len() - 1] {
            fs::write(&path, &valid[..length]).unwrap();
            assert_eq!(error(&path, &configuration), ErrorCode::InvalidStoredData);
        }
        let mut appended = valid;
        appended.push(0);
        fs::write(&path, appended).unwrap();
        assert_eq!(error(&path, &configuration), ErrorCode::InvalidStoredData);
    }

    #[test]
    fn distinguishes_future_version_foreign_owner_and_excess_payload() {
        let directory = tempfile::tempdir().unwrap();
        let configuration = configuration(directory.path());
        let (path, _) = stage_new(directory.path(), &configuration, b"payload").unwrap();
        let foreign = Configuration {
            owner: "example.foreign".into(),
            ..configuration.clone()
        };
        assert_eq!(error(&path, &foreign), ErrorCode::OwnerMismatch);
        let limited = Configuration {
            maximum_payload_bytes: 1,
            ..configuration.clone()
        };
        assert_eq!(error(&path, &limited), ErrorCode::InvalidStoredData);
        assert_eq!(
            stage_new(directory.path(), &limited, b"payload")
                .err()
                .unwrap()
                .code,
            ErrorCode::InvalidConfiguration
        );

        let mut bytes = fs::read(&path).unwrap();
        bytes[MAGIC.len()..PREFIX_BYTES].copy_from_slice(&(VERSION + 1).to_le_bytes());
        fs::write(&path, &bytes[..PREFIX_BYTES]).unwrap();
        assert_eq!(
            error(&path, &configuration),
            ErrorCode::UnsupportedFormatVersion
        );
    }

    #[cfg(unix)]
    #[test]
    fn refuses_a_final_record_symlink() {
        let directory = tempfile::tempdir().unwrap();
        let configuration = configuration(directory.path());
        let (path, _) = stage_new(directory.path(), &configuration, b"payload").unwrap();
        let link = directory.path().join("link");
        std::os::unix::fs::symlink(&*path, &link).unwrap();
        assert_eq!(error(&link, &configuration), ErrorCode::InvalidStoredData);
        assert_eq!(read(&path, &configuration).unwrap().payload, b"payload");
        let linked_directory = directory.path().join("linked-directory");
        std::os::unix::fs::symlink(directory.path(), &linked_directory).unwrap();
        assert_eq!(
            stage_new(&linked_directory, &configuration, b"payload")
                .err()
                .unwrap()
                .code,
            ErrorCode::InvalidStoredData
        );
    }
}
