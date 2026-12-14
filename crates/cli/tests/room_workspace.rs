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

// ── v0.43: speaker corrections and audio clips ───────────────────────────

fn never_restricted() -> bool {
    false
}

/// The same workspace the isolated CLI uses (`MINUTES_DATA_DIR/workspace`).
fn cli_workspace(dir: &Path) -> minutes_core::workspace::HarnessWorkspace {
    minutes_core::workspace::HarnessWorkspace::new(
        dir.join("state").join("workspace"),
        dir.join("meetings"),
        dir.join("state"),
    )
    .with_restriction_probe(never_restricted)
}

fn write_wav(path: &Path, sample_rate: u32, seconds: u32) {
    let spec = hound::WavSpec {
        channels: 1,
        sample_rate,
        bits_per_sample: 16,
        sample_format: hound::SampleFormat::Int,
    };
    let mut writer = hound::WavWriter::create(path, spec).unwrap();
    for i in 0..sample_rate * seconds {
        writer.write_sample((i % 1000) as i16).unwrap();
    }
    writer.finalize().unwrap();
}

#[test]
fn room_corrections_list_confirm_and_dismiss_through_the_cli() {
    let dir = tempfile::tempdir().unwrap();
    let minutes = isolated_minutes(dir.path());

    let output = minutes(&["room", "corrections", "list"]);
    assert!(!output.status.success());
    assert!(
        stderr(&output).contains("no active live session"),
        "{}",
        stderr(&output)
    );

    let workspace = cli_workspace(dir.path());
    let session = workspace
        .begin_session(minutes_core::workspace::SessionStart::new(
            minutes_core::pid::CaptureMode::Meeting,
        ))
        .unwrap();
    let sid = session.session_id().to_string();
    let corrections = workspace.path(minutes_core::workspace::CORRECTIONS_DIR);
    fs::write(
        corrections.join("sarah.yaml"),
        format!(
            "id: sarah\nsession_id: {sid}\nspeaker_label: SPEAKER_01\nutterance_ids: [{sid}/u000001]\nproposed_name: Sarah Chen\nevidence: \"'this is Sarah from finance'\"\nconfidence: high\nproposed_by: codex\nstatus: confirmed\n"
        ),
    )
    .unwrap();
    fs::write(
        corrections.join("wrong.yaml"),
        "id: wrong\nsession_id: another-session\nspeaker_label: SPEAKER_02\nproposed_name: Bob\nevidence: x\nproposed_by: codex\n",
    )
    .unwrap();

    let output = minutes(&["room", "corrections", "list", "--json"]);
    assert!(output.status.success(), "{}", stderr(&output));
    let listed: serde_json::Value = serde_json::from_slice(&output.stdout).unwrap();
    assert_eq!(listed["session_id"], sid.as_str());
    // The forged `status: confirmed` carries no authority.
    assert_eq!(listed["corrections"][0]["status"], "pending");
    assert_eq!(listed["corrections"][0]["unverified_status_claim"], true);
    assert_eq!(listed["invalid"][0]["file"], "wrong.yaml");

    let output = minutes(&["room", "corrections", "confirm", "../sarah"]);
    assert!(!output.status.success());
    let output = minutes(&["room", "corrections", "confirm", "sarah"]);
    assert!(output.status.success(), "{}", stderr(&output));
    assert!(String::from_utf8_lossy(&output.stdout).contains("Confirmed sarah"));
    let speakers =
        fs::read_to_string(workspace.path(minutes_core::workspace::SPEAKERS_FILE)).unwrap();
    assert!(speakers.contains("source: human_confirmed"), "{speakers}");
    assert!(speakers.contains("name: Sarah Chen"), "{speakers}");
    assert!(!dir.path().join("state").join("voices.db").exists());
    assert!(!dir.path().join("home").join("voices.db").exists());

    let output = minutes(&["room", "corrections", "dismiss", "sarah"]);
    assert!(
        !output.status.success(),
        "a confirmed correction was dismissed"
    );

    // An assistant child cannot decide corrections.
    let output = Command::new(env!("CARGO_BIN_EXE_minutes"))
        .env("MINUTES_CONFIG_PATH", dir.path().join("config.toml"))
        .env("MINUTES_DATA_DIR", dir.path().join("state"))
        .env("MINUTES_HOME", dir.path().join("home"))
        .env("MINUTES_CLI_RESTRICTED_POLICY", "deny")
        .args(["room", "corrections", "confirm", "sarah"])
        .output()
        .unwrap();
    assert!(!output.status.success());
    assert!(
        stderr(&output).contains("by a person"),
        "{}",
        stderr(&output)
    );

    let snapshot = workspace.finish_session(&sid).unwrap();
    assert_eq!(snapshot.confirmed_speakers.len(), 1);
}

#[test]
fn clip_cuts_retained_meeting_audio_and_refuses_restricted_or_pruned_audio() {
    let dir = tempfile::tempdir().unwrap();
    let minutes = isolated_minutes(dir.path());
    let meetings = dir.path().join("meetings");
    fs::create_dir_all(&meetings).unwrap();

    let md = meetings.join("2026-12-01-pricing-sync.md");
    fs::write(&md, "---\ntitle: Pricing sync\n---\nTranscript\n").unwrap();
    write_wav(&md.with_extension("wav"), 8_000, 4);

    let out = dir.path().join("clip.wav");
    let output = minutes(&[
        "clip",
        "pricing-sync",
        "00:01-00:03",
        "--out",
        out.to_str().unwrap(),
        "--json",
    ]);
    assert!(output.status.success(), "{}", stderr(&output));
    let report: serde_json::Value = serde_json::from_slice(&output.stdout).unwrap();
    assert_eq!(report["frames"], 16_000);
    assert_eq!(report["duration_ms"], 2_000);
    assert_eq!(report["clamped"], false);
    let reader = hound::WavReader::open(&out).unwrap();
    assert_eq!(reader.duration(), 16_000);
    assert_eq!(reader.spec().sample_rate, 8_000);

    // Never overwrites.
    let again = minutes(&[
        "clip",
        md.to_str().unwrap(),
        "1-2",
        "--out",
        out.to_str().unwrap(),
    ]);
    assert!(!again.status.success());

    // Default output lands in private storage when no call is live.
    let output = minutes(&["clip", md.to_str().unwrap(), "--start", "0", "--end", "1"]);
    assert!(output.status.success(), "{}", stderr(&output));
    let default_out = PathBuf::from(String::from_utf8(output.stdout).unwrap().trim_end());
    assert!(default_out.starts_with(dir.path().join("state").join("clips")));
    assert!(default_out.is_file());

    // During a live session the default is live/artifacts/.
    let workspace = cli_workspace(dir.path());
    let session = workspace
        .begin_session(minutes_core::workspace::SessionStart::new(
            minutes_core::pid::CaptureMode::Meeting,
        ))
        .unwrap();
    let output = minutes(&["clip", "pricing-sync", "2-3"]);
    assert!(output.status.success(), "{}", stderr(&output));
    let live_out = PathBuf::from(String::from_utf8(output.stdout).unwrap().trim_end());
    assert!(live_out.starts_with(workspace.path(minutes_core::workspace::ARTIFACTS_DIR)));
    let snapshot = workspace.finish_session(session.session_id()).unwrap();
    assert_eq!(snapshot.artifacts.len(), 1);
    assert!(snapshot.artifacts[0].path.is_file());

    // Restricted meetings are refused and nothing is written.
    let secret = meetings.join("2026-12-02-board.md");
    fs::write(&secret, "---\ntitle: Board\nsensitivity: restricted\n---\n").unwrap();
    write_wav(&secret.with_extension("wav"), 8_000, 2);
    let refused_out = dir.path().join("secret.wav");
    for target in [
        secret.to_str().unwrap(),
        secret.with_extension("wav").to_str().unwrap(),
    ] {
        let output = minutes(&[
            "clip",
            target,
            "0-1",
            "--out",
            refused_out.to_str().unwrap(),
        ]);
        assert!(!output.status.success(), "{target} was clipped");
        assert!(
            stderr(&output).contains("restricted"),
            "{}",
            stderr(&output)
        );
    }
    assert!(!refused_out.exists());

    // Pruned raw audio gets an honest, actionable message.
    let pruned = meetings.join("2026-11-01-retro.md");
    fs::write(&pruned, "---\ntitle: Retro\n---\n").unwrap();
    let output = minutes(&["clip", pruned.to_str().unwrap(), "0-1"]);
    assert!(!output.status.success());
    let error = stderr(&output);
    assert!(error.contains("no longer on disk"), "{error}");
    assert!(error.contains("retention"), "{error}");

    // Inverted ranges are rejected before any file is touched.
    let output = minutes(&["clip", md.to_str().unwrap(), "3-1"]);
    assert!(!output.status.success());
    assert!(
        stderr(&output).contains("invalid clip range"),
        "{}",
        stderr(&output)
    );
}
