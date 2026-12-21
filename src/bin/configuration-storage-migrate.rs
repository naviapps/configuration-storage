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
       configuration-storage-migrate list <STORE> <OWNER> <MAX_PAYLOAD_BYTES> [--source <generation|backup>] [CURSOR]
       configuration-storage-migrate export <STORE> <OWNER> <MAX_PAYLOAD_BYTES> <CANDIDATE_ID> <NEW_COPY>

Use absolute paths for STORE and NEW_COPY. MAX_PAYLOAD_BYTES must match the host's limit.";

enum Command<'a> {
    Upgrade,
    List {
        after: Option<&'a str>,
        source: Option<SnapshotCandidateSource>,
    },
    Export {
        id: &'a str,
        output: &'a Path,
    },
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
        ("list", rest) => {
            let (rest, source) = match rest {
                [flag, value, rest @ ..] if flag == "--source" => (rest, Some(value)),
                [rest @ .., flag, value] if flag == "--source" => (rest, Some(value)),
                _ => (rest, None),
            };
            let source = match source {
                Some(value) if value == "generation" => Some(SnapshotCandidateSource::Generation),
                Some(value) if value == "backup" => Some(SnapshotCandidateSource::Backup),
                Some(_) => return Err(input_error("--source must be generation or backup").into()),
                None => None,
            };
            let after = match rest {
                [] => None,
                [cursor] if cursor != "--source" => Some(text(cursor)?),
                _ => return Err(input_error(USAGE).into()),
            };
            Command::List { after, source }
        }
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
        Command::List { after, source } => {
            let page =
                store.list_snapshot_candidates(MAXIMUM_CANDIDATES_PER_PAGE, after, source)?;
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
            destination.create_copy::<Box<dyn Error>>(
                &candidate.snapshot.payload,
                maximum,
                || Ok(()),
            )?;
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
