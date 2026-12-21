use std::{
    env::{self, consts::EXE_SUFFIX},
    fs,
    path::PathBuf,
    process::{Command, Stdio},
};

const REPOSITORY: &str = "https://github.com/naviapps/configuration-storage.git";
const MIGRATION_COMMAND: &str = "configuration-storage-migrate";

fn main() -> Result<(), Box<dyn std::error::Error>> {
    let mut arguments = env::args_os().skip(1);
    let scratch = PathBuf::from(
        arguments
            .next()
            .ok_or("Expected a distribution directory")?,
    );
    let target = arguments.next().ok_or("Expected a Rust target")?;

    let head = Command::new("git")
        .args(["rev-parse", "--verify", "HEAD^{commit}"])
        .stderr(Stdio::inherit())
        .output()?;
    if !head.status.success() {
        return Err(format!("Could not resolve the checkout commit ({})", head.status).into());
    }
    let revision = std::str::from_utf8(&head.stdout)?.trim();

    let cargo_home = scratch.join("cargo-home");
    let fixture = scratch.join("fixture");
    let install = scratch.join("install");
    let build = scratch.join("target");
    fs::create_dir(&cargo_home)?;
    fs::create_dir(&fixture)?;

    let cargo = || {
        let mut command = Command::new("cargo");
        command.env("CARGO_HOME", &cargo_home);
        command
    };

    let status = cargo()
        .args([
            "install", "--locked", "--git", REPOSITORY, "--rev", revision,
        ])
        .args(["--features", "legacy-sqlite", "--bin", MIGRATION_COMMAND])
        .arg("--target")
        .arg(&target)
        .arg("--root")
        .arg(&install)
        .arg("--target-dir")
        .arg(&build)
        .status()?;
    if !status.success() {
        return Err(format!("Could not install the migration command ({status})").into());
    }

    let executable = install
        .join("bin")
        .join(format!("{MIGRATION_COMMAND}{EXE_SUFFIX}"));
    let status = cargo()
        .args([
            "run",
            "--locked",
            "--offline",
            "--example",
            "standalone-storage",
        ])
        .arg("--target")
        .arg(&target)
        .arg("--target-dir")
        .arg(&build)
        .arg("--")
        .arg(fixture)
        .arg(executable)
        .status()?;
    if !status.success() {
        return Err(format!("Could not verify the installed migration command ({status})").into());
    }
    Ok(())
}
