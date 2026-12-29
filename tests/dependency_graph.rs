use std::process::Command;

fn dependency_graph(features: &[&str]) -> String {
    let output = Command::new(env!("CARGO"))
        .current_dir(env!("CARGO_MANIFEST_DIR"))
        .args([
            "tree",
            "--locked",
            "--offline",
            "--edges",
            "normal,build",
            "--prefix",
            "none",
            "--no-dedupe",
            "--format",
            "{p}|{f}",
        ])
        .args(features)
        .output()
        .expect("cargo tree should run");
    assert!(
        output.status.success(),
        "cargo tree failed: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    String::from_utf8(output.stdout).expect("cargo tree should print UTF-8")
}

#[test]
fn sqlite_is_optional_and_bundled_when_enabled() {
    let default = dependency_graph(&[]);
    let legacy = dependency_graph(&["--features", "legacy-sqlite"]);
    for package in ["rusqlite", "libsqlite3-sys"] {
        let prefix = format!("{package} ");
        assert!(
            !default.lines().any(|line| line.starts_with(&prefix)),
            "default dependencies contain {package}:\n{default}"
        );
        let resolved_features: Vec<_> = legacy
            .lines()
            .filter(|line| line.starts_with(&prefix))
            .map(|line| line.split_once('|').unwrap().1)
            .collect();
        assert!(
            !resolved_features.is_empty()
                && resolved_features
                    .iter()
                    .all(|features| features.split(',').any(|name| name == "bundled")),
            "legacy dependencies must enable {package}/bundled:\n{legacy}"
        );
    }
}
