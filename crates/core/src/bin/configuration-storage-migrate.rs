use configuration_storage::{
    Configuration, ConfigurationStore, MAXIMUM_CANDIDATES_PER_PAGE, RecoveryDestination,
    SnapshotCandidateSource,
};
use std::{
    env,
    error::Error,
    ffi::{OsStr, OsString},
    io::{self, Write},
    path::{Path, PathBuf},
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
            let destination =
                RecoveryDestination::resolve(&store.configuration().directory, output, false)?;
            let candidate = store.read_snapshot_candidate(id)?;
            let payload = candidate
                .snapshot
                .payload
                .ok_or_else(|| input_error("Candidate does not contain a snapshot"))?;
            destination.create_copy::<Box<dyn Error>>(&payload, maximum, || Ok(()))?;
        }
    }
    Ok(())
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
    use configuration_storage::{ErrorCode, read_recovery_copy};
    use std::fs;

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
                RecoveryDestination::resolve(&store, path, false)
                    .unwrap_err()
                    .code,
                ErrorCode::InvalidRecoveryDestination,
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
        assert!(
            RecoveryDestination::resolve(&store, &workspace.path().join("copy.recovery"), false)
                .is_ok()
        );
    }
}
