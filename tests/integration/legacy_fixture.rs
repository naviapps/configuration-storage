use rusqlite::{Connection, params};
use sha2::{Digest, Sha256};
use std::path::Path;

/// Create a store file as the SQLite versions of this crate wrote it.
pub fn create(path: &Path, owner: &str, nonce: &str, payload: &[u8]) -> Connection {
    let database = Connection::open(path).unwrap();
    // The exact schema text matters, because reading compares it.
    database
        .execute_batch(concat!(
            "PRAGMA user_version=1;",
            "CREATE TABLE store_state (id INTEGER PRIMARY KEY CHECK(id=1), owner TEXT NOT NULL, ",
            "generation TEXT NOT NULL, payload BLOB NOT NULL, digest TEXT NOT NULL);"
        ))
        .unwrap();
    write(&database, owner, nonce, payload);
    database
}

pub fn write(database: &Connection, owner: &str, nonce: &str, payload: &[u8]) {
    database
        .execute(
            "INSERT OR REPLACE INTO store_state VALUES(1, ?1, ?2, ?3, ?4)",
            params![owner, nonce, payload, checksum(payload)],
        )
        .unwrap();
}

pub fn checksum(payload: &[u8]) -> String {
    Sha256::digest(payload)
        .iter()
        .map(|byte| format!("{byte:02x}"))
        .collect()
}
