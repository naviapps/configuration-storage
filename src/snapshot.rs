use crate::{Error, ErrorKind, Result};
use sha2::{Digest, Sha256};
use std::{
    fmt::{self, Write},
    str::FromStr,
};

/// Identifies one saved version of the payload.
///
/// It is derived from the stored bytes, so changed bytes always have a different generation. Treat
/// the text form as opaque.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
#[cfg_attr(feature = "serde", derive(serde::Serialize, serde::Deserialize))]
#[cfg_attr(feature = "serde", serde(try_from = "String", into = "String"))]
pub struct Generation(String);

impl Generation {
    /// Bind the write's nonce to the verified bytes.
    pub(crate) fn new(owner: &str, nonce: &str, checksum: impl AsRef<[u8]>) -> Self {
        let mut hash = Sha256::new();
        hash.update(b"configuration-storage:generation:v1\0");
        for part in [owner.as_bytes(), nonce.as_bytes(), checksum.as_ref()] {
            hash_length_prefixed(&mut hash, part);
        }
        Self(hex(hash.finalize().into()))
    }

    /// The text form, which [`str::parse`] accepts.
    pub fn as_str(&self) -> &str {
        &self.0
    }
}

impl fmt::Display for Generation {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

impl TryFrom<String> for Generation {
    type Error = Error;

    fn try_from(value: String) -> Result<Self> {
        let valid = value.len() == 64
            && value
                .bytes()
                .all(|byte| byte.is_ascii_digit() || (b'a'..=b'f').contains(&byte));
        if !valid {
            return Err(ErrorKind::InvalidInput.into());
        }
        Ok(Self(value))
    }
}

impl FromStr for Generation {
    type Err = Error;

    fn from_str(value: &str) -> Result<Self> {
        value.to_owned().try_into()
    }
}

impl From<Generation> for String {
    fn from(value: Generation) -> Self {
        value.0
    }
}

/// Verified bytes and the generation to save against.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Snapshot {
    /// Pass this to [`Store::save`](crate::Store::save) when replacing `payload`.
    pub generation: Generation,
    /// The saved bytes, which can be empty.
    pub payload: Vec<u8>,
}

/// A verified record with everything needed to write it again unchanged.
pub(crate) struct Record<Payload = Vec<u8>> {
    pub(crate) generation: Generation,
    pub(crate) payload: Payload,
    pub(crate) nonce: String,
    pub(crate) checksum: String,
}

impl Record {
    pub(crate) fn into_snapshot(self) -> Snapshot {
        Snapshot {
            generation: self.generation,
            payload: self.payload,
        }
    }

    pub(crate) fn matches(&self, snapshot: &Snapshot) -> bool {
        self.generation == snapshot.generation && self.payload == snapshot.payload
    }
}

pub(crate) fn payload_checksum(payload: &[u8]) -> String {
    hex(Sha256::digest(payload).into())
}

pub(crate) fn hash_length_prefixed(hash: &mut Sha256, bytes: &[u8]) {
    hash.update((bytes.len() as u64).to_le_bytes());
    hash.update(bytes);
}

pub(crate) fn hex(digest: [u8; 32]) -> String {
    let mut text = String::with_capacity(2 * digest.len());
    for byte in digest {
        write!(text, "{byte:02x}").expect("formatting into a string cannot fail");
    }
    text
}
