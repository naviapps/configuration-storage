//! Verified opaque snapshot bytes and their editing identity.

use crate::{InitializedSnapshot, digest_hex, hash_length_prefixed};
use sha2::{Digest, Sha256};

impl InitializedSnapshot {
    pub(crate) fn new(generation: String, payload: impl Into<Vec<u8>>) -> Self {
        Self {
            generation,
            payload: payload.into(),
        }
    }
}

pub(crate) fn payload_digest(data: &[u8]) -> String {
    digest_hex(Sha256::digest(data).into())
}

/// Opaque editing identity, bound to both the stored write nonce and verified bytes.
pub(crate) fn editing_generation(owner: &str, nonce: &str, checksum: impl AsRef<[u8]>) -> String {
    let mut hash = Sha256::new();
    hash.update(b"configuration-storage:generation:v1\0");
    for part in [owner.as_bytes(), nonce.as_bytes(), checksum.as_ref()] {
        hash_length_prefixed(&mut hash, part);
    }
    digest_hex(hash.finalize().into())
}

/// A verified record can borrow backend bytes until the caller needs to keep them.
pub(crate) struct VerifiedSnapshot<Payload = Vec<u8>> {
    pub(crate) generation: String,
    pub(crate) payload: Payload,
    pub(crate) nonce: String,
    pub(crate) checksum: String,
}

impl<Payload: Into<Vec<u8>>> VerifiedSnapshot<Payload> {
    pub(crate) fn into_snapshot(self) -> InitializedSnapshot {
        InitializedSnapshot::new(self.generation, self.payload)
    }
}

impl VerifiedSnapshot {
    pub(crate) fn matches(&self, generation: &str, payload: &[u8]) -> bool {
        self.generation == generation && self.payload == payload
    }
}

#[cfg(feature = "legacy-sqlite")]
impl VerifiedSnapshot<&[u8]> {
    pub(crate) fn into_owned(self) -> VerifiedSnapshot {
        VerifiedSnapshot {
            generation: self.generation,
            payload: self.payload.to_vec(),
            nonce: self.nonce,
            checksum: self.checksum,
        }
    }
}
