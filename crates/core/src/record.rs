//! Exact byte checks for store records and portable recovery copies.
use crate::{ErrorCode, Failure};
use sha2::{Digest, Sha256};
use std::io::{self, Read};

pub(crate) fn read_exact(
    input: &mut impl Read,
    bytes: &mut [u8],
    invalid: ErrorCode,
) -> Result<(), Failure> {
    input.read_exact(bytes).map_err(|error| {
        if error.kind() == io::ErrorKind::UnexpectedEof {
            Failure::new(invalid)
        } else {
            error.into()
        }
    })
}

pub(crate) fn require_eof(input: &mut impl Read, invalid: ErrorCode) -> Result<(), Failure> {
    match input.read_exact(&mut [0]) {
        Err(error) if error.kind() == io::ErrorKind::UnexpectedEof => Ok(()),
        Err(error) => Err(error.into()),
        Ok(()) => Err(Failure::new(invalid)),
    }
}

/// Compare synced bytes with the producer's record without allocating another payload.
/// When requested, hash the verified bytes during the same read.
pub(crate) fn verify_parts(
    input: &mut impl Read,
    parts: &[&[u8]],
    invalid: ErrorCode,
    mut digest: Option<&mut Sha256>,
) -> Result<(), Failure> {
    let mut buffer = [0; 64 * 1024];
    for part in parts {
        for expected in part.chunks(buffer.len()) {
            let actual = &mut buffer[..expected.len()];
            read_exact(input, actual, invalid)?;
            if actual != expected {
                return Err(Failure::new(invalid));
            }
            if let Some(digest) = &mut digest {
                digest.update(actual);
            }
        }
    }
    require_eof(input, invalid)
}
