use configuration_storage::{
    Configuration, ConfigurationStore, MAXIMUM_CANDIDATES_PER_PAGE, SnapshotCandidateSource,
    write_recovery_copy,
};
use std::{
    env,
    error::Error,
    ffi::{OsStr, OsString},
    fs,
    io::{self, Write},
    path::{Component, Path, PathBuf},
    process::ExitCode,
};

const USAGE: &str = "\
Usage: configuration-storage-migrate upgrade <STORE> <OWNER> <MAX_PAYLOAD_BYTES>
       configuration-storage-migrate list <STORE> <OWNER> <MAX_PAYLOAD_BYTES> [CURSOR]
       configuration-storage-migrate export <STORE> <OWNER> <MAX_PAYLOAD_BYTES> <CANDIDATE_ID> <NEW_COPY>

Use absolute paths for STORE and NEW_COPY. MAX_PAYLOAD_BYTES must match the host's limit.";

enum Command<'a> {
    Upgrade,
    List(Option<&'a str>),
    Export { id: &'a str, output: &'a Path },
}

fn input_error(message: &str) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidInput, message)
}

fn text(argument: &OsStr) -> io::Result<&str> {
    argument
        .to_str()
        .ok_or_else(|| input_error("Expected UTF-8 for command and identifiers"))
}

fn run(args: &[OsString], mut stdout: impl Write) -> Result<(), Box<dyn Error>> {
    if matches!(args, [help] if help == "--help" || help == "-h") {
        writeln!(stdout, "{USAGE}")?;
        return Ok(());
    }
    let [action, directory, owner, maximum, rest @ ..] = args else {
        return Err(input_error(USAGE).into());
    };
    let command = match (text(action)?, rest) {
        ("upgrade", []) => Command::Upgrade,
        ("list", []) => Command::List(None),
        ("list", [cursor]) => Command::List(Some(text(cursor)?)),
        ("export", [id, output]) => Command::Export {
            id: text(id)?,
            output: Path::new(output),
        },
        _ => return Err(input_error(USAGE).into()),
    };
    let maximum = text(maximum)?
        .parse()
        .map_err(|_| input_error("MAX_PAYLOAD_BYTES must be an integer"))?;
    let store = ConfigurationStore::open_existing(Configuration {
        directory: PathBuf::from(directory),
        owner: text(owner)?.to_owned(),
        maximum_payload_bytes: maximum,
    })?;
    match command {
        Command::Upgrade => store.migrate_legacy()?,
        Command::List(after) => {
            let page = store.list_snapshot_candidates(MAXIMUM_CANDIDATES_PER_PAGE, after, None)?;
            for reference in page.candidates {
                let source = match reference.source {
                    SnapshotCandidateSource::Generation => "generation",
                    SnapshotCandidateSource::Backup => "backup",
                };
                let selected = reference
                    .is_selected
                    .map_or("unknown", |value| if value { "true" } else { "false" });
                writeln!(stdout, "candidate\t{}\t{source}\t{selected}", reference.id)?;
            }
            if let Some(cursor) = page.next_cursor {
                writeln!(stdout, "next\t{cursor}")?;
            }
        }
        Command::Export { id, output } => {
            let (parent, destination) =
                recovery_destination(output, &store.configuration().directory)?;
            let candidate = store.read_snapshot_candidate(id)?;
            let payload = candidate
                .snapshot
                .payload
                .ok_or_else(|| input_error("Candidate does not contain a snapshot"))?;
            let staging = tempfile::tempdir_in(&parent)?;
            let staged_copy = staging.path().join("recovery-copy");
            write_recovery_copy(&staged_copy, &payload, maximum)?;
            tempfile::TempPath::try_from_path(staged_copy)?
                .persist_noclobber(destination)
                .map_err(|error| error.error)?;
            #[cfg(unix)]
            fs::File::open(parent)?.sync_all()?;
        }
    }
    Ok(())
}

fn recovery_destination(output: &Path, store_root: &Path) -> io::Result<(PathBuf, PathBuf)> {
    let bytes = output.as_os_str().as_encoded_bytes();
    if !output.is_absolute()
        || output.components().any(|part| part == Component::ParentDir)
        || bytes.ends_with(b"/")
        || bytes.ends_with(b"/.")
        || cfg!(windows) && (bytes.ends_with(b"\\") || bytes.ends_with(b"\\."))
    {
        return Err(input_error("NEW_COPY must be an absolute file path"));
    }
    let name = output
        .file_name()
        .ok_or_else(|| input_error("NEW_COPY must name a file"))?;
    let parent = output
        .parent()
        .ok_or_else(|| input_error("NEW_COPY must name a file"))?
        .canonicalize()?;
    let store_id = directory_identity(store_root)?;
    // Canonical path spellings can differ for the same case-insensitive directory.
    for ancestor in parent.ancestors() {
        if directory_identity(ancestor)? == store_id {
            return Err(input_error("NEW_COPY must be outside the store"));
        }
    }
    let destination = parent.join(name);
    Ok((parent, destination))
}

#[cfg(unix)]
fn directory_identity(path: &Path) -> io::Result<(u64, u128)> {
    use std::os::unix::fs::MetadataExt;

    let metadata = fs::metadata(path)?;
    if !metadata.is_dir() {
        return Err(input_error("Expected a directory"));
    }
    Ok((metadata.dev(), metadata.ino().into()))
}

#[cfg(windows)]
fn directory_identity(path: &Path) -> io::Result<(u64, u128)> {
    use std::{
        mem::{MaybeUninit, size_of},
        os::windows::{fs::OpenOptionsExt, io::AsRawHandle},
    };
    use windows_sys::Win32::Storage::FileSystem::{
        FILE_FLAG_BACKUP_SEMANTICS, FILE_ID_INFO, FILE_READ_ATTRIBUTES, FileIdInfo,
        GetFileInformationByHandleEx,
    };

    let file = fs::OpenOptions::new()
        .access_mode(FILE_READ_ATTRIBUTES)
        .custom_flags(FILE_FLAG_BACKUP_SEMANTICS)
        .open(path)?;
    if !file.metadata()?.is_dir() {
        return Err(input_error("Expected a directory"));
    }
    let mut info = MaybeUninit::<FILE_ID_INFO>::uninit();
    // The handle is live and the buffer matches the selected information class.
    if unsafe {
        GetFileInformationByHandleEx(
            file.as_raw_handle(),
            FileIdInfo,
            info.as_mut_ptr().cast(),
            size_of::<FILE_ID_INFO>() as u32,
        )
    } == 0
    {
        return Err(io::Error::last_os_error());
    }
    // The successful call initialized the buffer.
    let info = unsafe { info.assume_init() };
    Ok((
        info.VolumeSerialNumber,
        u128::from_ne_bytes(info.FileId.Identifier),
    ))
}

#[cfg(not(any(unix, windows)))]
fn directory_identity(_: &Path) -> io::Result<(u64, u128)> {
    Err(io::Error::new(
        io::ErrorKind::Unsupported,
        "Checking directory identity is unsupported on this platform",
    ))
}

fn main() -> ExitCode {
    let args: Vec<_> = env::args_os().skip(1).collect();
    match run(&args, io::stdout().lock()) {
        Ok(()) => ExitCode::SUCCESS,
        Err(error) => {
            eprintln!("configuration-storage-migrate: {error}");
            ExitCode::FAILURE
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use configuration_storage::read_recovery_copy;

    #[test]
    fn export_keeps_original_payload_and_refuses_to_replace_any_destination() {
        let workspace = tempfile::tempdir().unwrap();
        let root = workspace.path().join("Store");
        let store = ConfigurationStore::open(Configuration {
            directory: root.clone(),
            owner: "cli.tests".to_owned(),
            maximum_payload_bytes: 1024,
        })
        .unwrap();
        let payload = b"opaque\0configuration\xff";
        store.save(None, payload).unwrap();
        let args = [
            OsString::from("list"),
            root.into_os_string(),
            OsString::from("cli.tests"),
            OsString::from("1024"),
        ];
        let mut listing = Vec::new();
        run(&args, &mut listing).unwrap();
        let listing = String::from_utf8(listing).unwrap();
        let [label, id, source, selected] = listing.trim_end().split('\t').collect::<Vec<_>>()[..]
        else {
            panic!("unexpected candidate listing");
        };
        assert_eq!(
            (label, source, selected),
            ("candidate", "generation", "true")
        );

        let copy = workspace.path().join("snapshot.recovery");
        let mut args = args.to_vec();
        args[0] = "export".into();
        args.extend([id.into(), copy.clone().into_os_string()]);
        run(&args, io::sink()).unwrap();
        assert_eq!(read_recovery_copy(&copy, 1024).unwrap().payload, payload);

        fs::write(&copy, b"previous contents").unwrap();
        let error = run(&args, io::sink()).unwrap_err();
        assert_eq!(
            error.downcast_ref::<io::Error>().unwrap().kind(),
            io::ErrorKind::AlreadyExists,
        );
        assert_eq!(fs::read(copy).unwrap(), b"previous contents");
    }

    #[test]
    fn refuses_outputs_inside_the_store_even_through_a_directory_alias() {
        let workspace = tempfile::tempdir().unwrap();
        let store = workspace.path().join("ConfigurationStorage");
        fs::create_dir_all(store.join("BackupsV2")).unwrap();
        let rejected = |path: &Path| {
            assert_eq!(
                recovery_destination(path, &store).unwrap_err().kind(),
                io::ErrorKind::InvalidInput,
            );
        };
        rejected(&store.join("BackupsV2/new.recovery"));

        let folded = workspace.path().join("configurationstorage");
        if folded.is_dir() {
            rejected(&folded.join("new.recovery"));
        }
        #[cfg(unix)]
        {
            let alias = workspace.path().join("alias");
            std::os::unix::fs::symlink(&store, &alias).unwrap();
            rejected(&alias.join("new.recovery"));
        }
        assert!(recovery_destination(&workspace.path().join("copy.recovery"), &store).is_ok());
    }
}
