//! `minutes room` as a universal bring-your-own-harness launcher (RFC 0009).

use std::fs;
use std::path::{Path, PathBuf};
use std::process::{Command, Output};

fn isolated_minutes(dir: &Path) -> impl Fn(&[&str]) -> Output + '_ {
    let config = dir.join("config.toml");
    fs::create_dir_all(dir.join("state")).unwrap();
    fs::write(
        &config,
        format!(
            "output_dir = {}\n",
            serde_json::to_string(&dir.join("meetings")).unwrap()
        ),
    )
    .unwrap();
    move |args: &[&str]| {
        Command::new(env!("CARGO_BIN_EXE_minutes"))
            .env("MINUTES_CONFIG_PATH", dir.join("config.toml"))
            .env("MINUTES_DATA_DIR", dir.join("state"))
            .env("MINUTES_HOME", dir.join("home"))
            .env_remove("MINUTES_CLI_RESTRICTED_POLICY")
            // Behave as if launched from an ordinary terminal.
            .env_remove("REX_SESSION")
            .env_remove("REX_BLOCK")
            .env_remove("HERDR_ENV")
            .args(args)
            .output()
            .unwrap()
    }
}

fn stderr(output: &Output) -> String {
    String::from_utf8_lossy(&output.stderr).into_owned()
}

#[test]
fn print_path_materializes_the_workspace_and_prints_only_its_path() {
    let dir = tempfile::tempdir().unwrap();
    let minutes = isolated_minutes(dir.path());
    let workspace = dir.path().join("state").join("workspace");
    fs::create_dir_all(&workspace).unwrap();
    fs::write(workspace.join("WORKSPACE.md"), "Answer tersely.\n").unwrap();

    let output = minutes(&["room", "--print-path"]);
    assert!(output.status.success(), "{}", stderr(&output));
    let stdout = String::from_utf8(output.stdout).unwrap();
    assert_eq!(PathBuf::from(stdout.trim_end()), workspace);
    assert_eq!(stdout.lines().count(), 1, "stdout must be just the path");

    for file in ["AGENTS.md", "CLAUDE.md", "skills/live/SKILL.md"] {
        assert!(workspace.join(file).is_file(), "{file} missing");
    }
    let agents = fs::read_to_string(workspace.join("AGENTS.md")).unwrap();
    assert!(agents.contains("live/notes.md"));
    assert!(agents.contains(&dir.path().join("meetings").display().to_string()));
    assert_eq!(
        fs::read_to_string(workspace.join("WORKSPACE.md")).unwrap(),
        "Answer tersely.\n"
    );
    assert!(!workspace.join("live").exists());

    // Repeatable: a second call validates and prints the same path.
    let again = minutes(&["room", "--print-path"]);
    assert!(again.status.success(), "{}", stderr(&again));
    assert_eq!(String::from_utf8(again.stdout).unwrap(), stdout);
}

#[test]
fn plain_host_is_the_default_outside_rex_and_herdr() {
    let dir = tempfile::tempdir().unwrap();
    let minutes = isolated_minutes(dir.path());
    let workspace = dir.path().join("state").join("workspace");

    let output = minutes(&[
        "room",
        "--agent",
        "codex --profile fast",
        "--dry-run",
        "--json",
    ]);
    assert!(output.status.success(), "{}", stderr(&output));
    let result: serde_json::Value = serde_json::from_slice(&output.stdout).unwrap();
    assert_eq!(result["host"], "plain");
    assert_eq!(result["capabilities"]["open_layout"], false);
    assert_eq!(result["workspace_dir"], workspace.display().to_string());
    assert_eq!(result["commands"][0]["program"], "codex");
    assert_eq!(
        result["commands"][0]["args"],
        serde_json::json!(["--profile", "fast"])
    );
    // Dry runs never write.
    assert!(!workspace.exists());

    let output = minutes(&["room", "--host", "plain", "--no-agent", "--json"]);
    assert!(output.status.success(), "{}", stderr(&output));
    let result: serde_json::Value = serde_json::from_slice(&output.stdout).unwrap();
    assert_eq!(result["host"], "plain");
    assert_eq!(result["commands"], serde_json::json!([]));
    assert!(workspace.join("AGENTS.md").is_file());
}

#[test]
fn custom_cwd_is_used_untouched() {
    let dir = tempfile::tempdir().unwrap();
    let minutes = isolated_minutes(dir.path());
    let project = dir.path().join("project");
    fs::create_dir_all(&project).unwrap();
    let cwd = project.to_str().unwrap();

    let output = minutes(&[
        "room",
        "--host",
        "plain",
        "--no-agent",
        "--cwd",
        cwd,
        "--json",
    ]);
    assert!(output.status.success(), "{}", stderr(&output));
    let result: serde_json::Value = serde_json::from_slice(&output.stdout).unwrap();
    assert_eq!(result["workspace_dir"], cwd);
    assert_eq!(fs::read_dir(&project).unwrap().count(), 0);

    let conflict = minutes(&["room", "--print-path", "--cwd", cwd]);
    assert!(!conflict.status.success());
}

#[test]
fn restricted_sessions_never_get_a_room() {
    let dir = tempfile::tempdir().unwrap();
    let minutes = isolated_minutes(dir.path());
    let workspace = dir.path().join("state").join("workspace");

    let started = minutes(&["sensitive", "start", "--title", "Synthetic private meeting"]);
    assert!(started.status.success(), "{}", stderr(&started));

    for args in [
        &["room", "--print-path"][..],
        &["room", "--host", "plain", "--no-agent"][..],
    ] {
        let output = minutes(args);
        assert!(
            !output.status.success(),
            "{args:?} opened a restricted room"
        );
        let error = stderr(&output);
        assert!(error.contains("restricted"), "{error}");
        assert!(output.stdout.is_empty());
    }
    assert!(!workspace.join("AGENTS.md").exists());
    assert!(!workspace.join("live").exists());

    let stopped = minutes(&["sensitive", "stop"]);
    assert!(stopped.status.success(), "{}", stderr(&stopped));
    let output = minutes(&["room", "--print-path"]);
    assert!(output.status.success(), "{}", stderr(&output));
}
