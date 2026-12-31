use configuration_storage::{
    MAX_PAGE_SIZE, MAX_PAYLOAD_BYTES, Options, RecoveryDestination, SnapshotSource, Store,
};
use std::{
    env,
    error::Error,
    ffi::{OsStr, OsString},
    io::{self, Write},
    path::Path,
    process::ExitCode,
};

const USAGE: &str = "\
Usage: configuration-storage-migrate upgrade <STORE> <OWNER>
       configuration-storage-migrate list <STORE> <OWNER> [--source <generation|backup>] [AFTER]
       configuration-storage-migrate export <STORE> <OWNER> <SNAPSHOT_ID> <NEW_FILE>

upgrade  Convert a SQLite store and its backup. The SQLite files are kept.
list     Print each snapshot's ID, source and whether it is selected.
export   Write one snapshot to a recovery copy. An existing file is never replaced.

STORE and NEW_FILE are absolute paths.";

type Result<T> = std::result::Result<T, Box<dyn Error>>;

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

fn run(args: &[OsString], mut stdout: impl Write) -> Result<()> {
    if matches!(args, [help] if help == "--help" || help == "-h") {
        writeln!(stdout, "{USAGE}")?;
        return Ok(());
    }
    let [action, directory, owner, rest @ ..] = args else {
        return Err(USAGE.into());
    };
    let open =
        || -> Result<Store> { Ok(Store::open_existing(Options::new(directory, text(owner)?))?) };
    match (text(action)?, rest) {
        ("upgrade", []) => open()?.migrate_legacy()?,
        ("list", rest) => {
            let (source, after) = parse_list(rest)?;
            list(&open()?, source, after, stdout)?;
        }
        ("export", [id, output]) => export(&open()?, text(id)?, Path::new(output))?,
        _ => return Err(USAGE.into()),
    }
    Ok(())
}

fn text(argument: &OsStr) -> Result<&str> {
    argument
        .to_str()
        .ok_or_else(|| "expected UTF-8 text".into())
}

fn parse_list(args: &[OsString]) -> Result<(Option<SnapshotSource>, Option<&str>)> {
    let (source, rest) = match args {
        [flag, source, rest @ ..] if flag == "--source" => (Some(source), rest),
        [rest @ .., flag, source] if flag == "--source" => (Some(source), rest),
        rest => (None, rest),
    };
    let source = match source.map(|source| text(source)).transpose()? {
        Some("generation") => Some(SnapshotSource::Generation),
        Some("backup") => Some(SnapshotSource::Backup),
        Some(_) => return Err("--source must be generation or backup".into()),
        None => None,
    };
    match rest {
        [] => Ok((source, None)),
        [after] if after != "--source" => Ok((source, Some(text(after)?))),
        _ => Err(USAGE.into()),
    }
}

fn list(
    store: &Store,
    source: Option<SnapshotSource>,
    after: Option<&str>,
    mut stdout: impl Write,
) -> Result<()> {
    let page = store.snapshots(source, after, MAX_PAGE_SIZE)?;
    for snapshot in page.snapshots {
        let source = match snapshot.source {
            SnapshotSource::Generation => "generation",
            SnapshotSource::Backup => "backup",
        };
        let selected = match snapshot.selected {
            Some(true) => "true",
            Some(false) => "false",
            None => "unknown",
        };
        writeln!(stdout, "snapshot\t{}\t{source}\t{selected}", snapshot.id)?;
    }
    if let Some(next) = page.next {
        writeln!(stdout, "next\t{next}")?;
    }
    Ok(())
}

fn export(store: &Store, id: &str, output: &Path) -> Result<()> {
    let destination = RecoveryDestination::resolve(store.directory(), output, false)?;
    let payload = store.read_snapshot(id)?.snapshot.payload;
    destination.create(&payload, MAX_PAYLOAD_BYTES, || Ok(()))
}
