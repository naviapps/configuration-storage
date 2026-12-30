use std::{
    fs,
    path::{Path, PathBuf},
};

pub(crate) const FAMILY_SUFFIXES: [&str; 4] = ["", "-journal", "-wal", "-shm"];

pub(crate) fn family_member(database: &Path, suffix: &str) -> PathBuf {
    let mut name = database.as_os_str().to_owned();
    name.push(suffix);
    name.into()
}

pub(crate) fn family_bytes(database: &Path) -> [Option<Vec<u8>>; 4] {
    FAMILY_SUFFIXES.map(|suffix| {
        let path = family_member(database, suffix);
        match fs::read(&path) {
            Ok(bytes) => Some(bytes),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => None,
            Err(error) => panic!("read {}: {error}", path.display()),
        }
    })
}
