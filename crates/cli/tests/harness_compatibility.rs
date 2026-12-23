//! RFC 0009 v0.45: Open Workspace Specification (v1) & 4-Harness Compatibility Suite.
//!
//! Validates Minutes' declarative harness workspace and OS-enforced Scoped Rooms
//! against the normative v1 specification (`docs/specs/workspace-v1.md`) and
//! committed JSON Schemas (`docs/specs/schemas/v1/*.schema.json`) across all four
//! tier-1 harnesses: Codex, Claude Code, OpenCode, and Pi.

use minutes_core::pid::CaptureMode;
use minutes_core::scoped_room::{
    IsolationBackend, RoomMode, ScopedRoomExporter, ScopedRoomSpec, TrustMode,
};
use minutes_core::workspace::{
    FileOwnership, HarnessWorkspace, SessionStart, AGENDA_FILE, ARTIFACTS_DIR, CONTEXT_FILE,
    CORRECTIONS_DIR, DEBRIEF_SKILL_FILE, LIVE_SKILL_FILE, NOTES_FILE, PREP_SKILL_FILE,
    SESSION_FILE, SPEAKERS_FILE, TRANSCRIPT_JSONL_FILE, TRANSCRIPT_MD_FILE, USER_WORKSPACE_FILE,
    WORKSPACE_SCHEMA_VERSION,
};
use serde_json::Value;
use std::collections::BTreeSet;
use std::fs;
use std::path::{Path, PathBuf};
use std::process::{Command, Output};

const TIER1_HARNESSES: [(&str, &[&str], &str); 4] = [
    ("codex", &["--profile", "fast"], "AGENTS.md"),
    ("claude", &["--model", "opus"], "CLAUDE.md"),
    ("opencode", &["run"], "AGENTS.md"),
    (
        "pi",
        &["--model", "anthropic/claude-sonnet-4-5"],
        "AGENTS.md",
    ),
];

fn repo_root() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .parent()
        .expect("crates/")
        .parent()
        .expect("repo root")
        .to_path_buf()
}

fn never_restricted() -> bool {
    false
}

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
            .env_remove("REX_SESSION")
            .env_remove("REX_BLOCK")
            .env_remove("HERDR_ENV")
            .args(args)
            .output()
            .unwrap()
    }
}

fn cli_workspace(dir: &Path) -> HarnessWorkspace {
    HarnessWorkspace::new(
        dir.join("state").join("workspace"),
        dir.join("meetings"),
        dir.join("state"),
    )
    .with_restriction_probe(never_restricted)
}

fn stderr(output: &Output) -> String {
    String::from_utf8_lossy(&output.stderr).into_owned()
}

fn load_schema(name: &str) -> Value {
    let path = repo_root()
        .join("docs")
        .join("specs")
        .join("schemas")
        .join("v1")
        .join(name);
    let raw = fs::read_to_string(&path)
        .unwrap_or_else(|e| panic!("failed to read schema {}: {e}", path.display()));
    serde_json::from_str(&raw)
        .unwrap_or_else(|e| panic!("invalid JSON in schema {}: {e}", path.display()))
}

/// Strict Draft 2020-12 subset validator covering every keyword used in
/// `docs/specs/schemas/v1/*.schema.json`. Keeps schemas and Rust structs
/// provably locked together with zero extra crate dependencies.
///
/// The schemas allow unknown fields, as harnesses must. This checks what Minutes
/// itself writes, so here a field that no schema describes is a failure.
fn validate_against_schema(value: &Value, schema: &Value, path: &str) {
    if let Some(expected_const) = schema.get("const") {
        assert_eq!(
            value, expected_const,
            "{path}: expected const {expected_const}, got {value}"
        );
    }

    if let Some(enum_values) = schema.get("enum").and_then(Value::as_array) {
        assert!(
            enum_values.contains(value),
            "{path}: value {value} not in enum {enum_values:?}"
        );
    }

    if let Some(expected_type) = schema.get("type") {
        let allowed: Vec<&str> = match expected_type {
            Value::String(s) => vec![s.as_str()],
            Value::Array(arr) => arr.iter().filter_map(Value::as_str).collect(),
            other => panic!("{path}: unsupported schema type declaration {other}"),
        };
        let actual = json_type_name(value);
        let ok = allowed.iter().any(|t| match *t {
            "integer" => value.as_i64().is_some() || value.as_u64().is_some(),
            other => other == actual,
        });
        assert!(
            ok,
            "{path}: type mismatch — expected one of {allowed:?}, got {actual} ({value})"
        );
    }

    if let Some(s) = value.as_str() {
        if let Some(min_len) = schema.get("minLength").and_then(Value::as_u64) {
            assert!(
                s.chars().count() as u64 >= min_len,
                "{path}: string {s:?} shorter than minLength {min_len}"
            );
        }
        if let Some(max_len) = schema.get("maxLength").and_then(Value::as_u64) {
            assert!(
                s.chars().count() as u64 <= max_len,
                "{path}: string {s:?} longer than maxLength {max_len}"
            );
        }
        if schema.get("format").and_then(Value::as_str) == Some("date-time") {
            chrono::DateTime::parse_from_rfc3339(s)
                .unwrap_or_else(|e| panic!("{path}: invalid RFC 3339 date-time {s:?}: {e}"));
        }
    }

    if let Some(minimum) = schema.get("minimum").and_then(Value::as_i64) {
        if let Some(n) = value.as_i64() {
            assert!(n >= minimum, "{path}: {n} < minimum {minimum}");
        }
    }

    if let Some(obj) = value.as_object() {
        if let Some(required) = schema.get("required").and_then(Value::as_array) {
            for req in required.iter().filter_map(Value::as_str) {
                assert!(
                    obj.contains_key(req),
                    "{path}: missing required key {req:?} in {value}"
                );
            }
        }
        let properties = schema.get("properties").and_then(Value::as_object);
        for (key, child_val) in obj {
            let child_path = format!("{path}.{key}");
            if let Some(child_schema) = properties.and_then(|p| p.get(key)) {
                validate_against_schema(child_val, child_schema, &child_path);
            } else if properties.is_some() {
                panic!("{path}: Minutes wrote {key:?}, which the v1 schema does not describe");
            }
        }
    }

    if let Some(arr) = value.as_array() {
        if let Some(item_schema) = schema.get("items") {
            for (idx, item) in arr.iter().enumerate() {
                validate_against_schema(item, item_schema, &format!("{path}[{idx}]"));
            }
        }
    }
}

fn json_type_name(value: &Value) -> &'static str {
    match value {
        Value::Null => "null",
        Value::Bool(_) => "boolean",
        Value::Number(_) => "number",
        Value::String(_) => "string",
        Value::Array(_) => "array",
        Value::Object(_) => "object",
    }
}

fn write_sample_corpus(meetings_dir: &Path) {
    fs::create_dir_all(meetings_dir).unwrap();
    fs::write(
        meetings_dir.join("2026-12-10-pricing-sync.md"),
        r#"---
title: Q1 Pricing Sync
type: meeting
date: 2026-12-10T10:00:00
attendees:
  - Sarah Chen
  - Mat Silverstein
---

# Q1 Pricing Sync

Sarah agreed to send the enterprise tier numbers by Friday.
"#,
    )
    .unwrap();
    fs::write(
        meetings_dir.join("2026-12-11-board-exec.md"),
        r#"---
title: Confidential Board Session
type: meeting
date: 2026-12-11T15:00:00
sensitivity: restricted
attendees:
  - Secret Board Member
---

Restricted executive discussion that must never enter a workspace or scoped room.
"#,
    )
    .unwrap();
    fs::write(
        meetings_dir.join("2026-12-12-no-capture.md"),
        r#"---
title: HR 1:1
type: meeting
date: 2026-12-12T11:00:00
capture: none
attendees:
  - Private Colleague
---

Must be excluded because capture is none.
"#,
    )
    .unwrap();
    fs::write(
        meetings_dir.join("2026-12-13-malformed.md"),
        "---\ntitle: [unterminated\n---\nCorrupt frontmatter must fail closed.\n",
    )
    .unwrap();
}

#[test]
fn workspace_v1_schemas_validate_live_and_scoped_outputs() {
    let session_schema = load_schema("session.schema.json");
    let utterance_schema = load_schema("transcript-utterance.schema.json");
    let manifest_schema = load_schema("scoped-room-manifest.schema.json");
    let room_result_schema = load_schema("room-result.schema.json");

    for (name, schema) in [
        ("session.schema.json", &session_schema),
        ("transcript-utterance.schema.json", &utterance_schema),
        ("scoped-room-manifest.schema.json", &manifest_schema),
        ("room-result.schema.json", &room_result_schema),
    ] {
        assert_eq!(
            schema["$schema"], "https://json-schema.org/draft/2020-12/schema",
            "{name} must declare Draft 2020-12"
        );
    }

    let dir = tempfile::tempdir().unwrap();
    write_sample_corpus(&dir.path().join("meetings"));
    let minutes = isolated_minutes(dir.path());
    let workspace = cli_workspace(dir.path());

    // 1. Validate live/session.json and live/transcript.jsonl against v1 schemas.
    let mut start = SessionStart::new(CaptureMode::Meeting);
    start.title = Some("Pricing follow-up".into());
    start.language = Some("en".into());
    start.agenda = Some("- Review enterprise tier\n".into());
    start.context = Some("Follow-up to 2026-12-10 pricing sync.\n".into());
    let mut session = workspace.begin_session(start).unwrap();
    session
        .append_utterance(
            chrono::Local::now(),
            12_000,
            3_500,
            Some("SPEAKER_01"),
            "Hi, this is Sarah from finance.",
        )
        .unwrap();
    session
        .append_utterance(
            chrono::Local::now(),
            16_000,
            2_000,
            None,
            "Let's confirm the Q1 launch date.",
        )
        .unwrap();

    let session_json: Value =
        serde_json::from_str(&fs::read_to_string(workspace.path(SESSION_FILE)).unwrap()).unwrap();
    assert_eq!(session_json["schema_version"], WORKSPACE_SCHEMA_VERSION);
    validate_against_schema(&session_json, &session_schema, "live/session.json");

    let transcript_jsonl = fs::read_to_string(workspace.path(TRANSCRIPT_JSONL_FILE)).unwrap();
    let lines: Vec<&str> = transcript_jsonl.lines().collect();
    assert_eq!(lines.len(), 2);
    for (idx, line) in lines.iter().enumerate() {
        let val: Value = serde_json::from_str(line).unwrap();
        validate_against_schema(&val, &utterance_schema, &format!("transcript.jsonl[{idx}]"));
    }

    // 2. Validate evidence/manifest.json for a Scoped Room against v1 schema.
    let exporter = ScopedRoomExporter::new(
        dir.path().join("state").join("rooms"),
        dir.path().join("meetings"),
        dir.path().join("state"),
    )
    .with_workspace(workspace.clone())
    .with_restriction_probe(never_restricted);
    let room = exporter
        .export(&ScopedRoomSpec {
            mode: RoomMode::Live,
            allow_network: false,
            ..ScopedRoomSpec::default()
        })
        .unwrap();
    let manifest_json: Value =
        serde_json::from_str(&fs::read_to_string(room.evidence_dir.join("manifest.json")).unwrap())
            .unwrap();
    validate_against_schema(&manifest_json, &manifest_schema, "evidence/manifest.json");
    assert_eq!(manifest_json["trust_mode"], "scoped_room");
    assert_eq!(
        manifest_json["exported_meetings"].as_array().unwrap().len(),
        1
    );
    assert_eq!(manifest_json["excluded_restricted_count"], 3);
    assert_eq!(manifest_json["live_session_id"], session.session_id());

    // 3. Validate `minutes room --json` output against room-result.schema.json.
    let out = minutes(&[
        "room",
        "--mode",
        "live",
        "--agent",
        "codex",
        "--dry-run",
        "--json",
    ]);
    assert!(out.status.success(), "{}", stderr(&out));
    let room_result: Value = serde_json::from_slice(&out.stdout).unwrap();
    validate_against_schema(&room_result, &room_result_schema, "minutes room --json");
    assert_eq!(room_result["trust_mode"], "trusted_local");
    assert_eq!(
        room_result["capabilities"]["preemptible_agent_delivery"],
        false
    );

    room.cleanup().unwrap();
    workspace.finish_session(session.session_id()).unwrap();
}

#[test]
fn reference_skills_meet_v1_spec_and_four_harness_discovery_rules() {
    let dir = tempfile::tempdir().unwrap();
    let workspace = cli_workspace(dir.path());
    workspace.materialize().unwrap();

    for (expected_name, rel_path, mode_specific_needle) in [
        ("prep", PREP_SKILL_FILE, "evidence/meetings/"),
        ("live", LIVE_SKILL_FILE, "writable/notes.md"),
        ("debrief", DEBRIEF_SKILL_FILE, "writable/artifacts/"),
    ] {
        // Must live one directory deep under skills/<name>/SKILL.md (OpenCode,
        // Codex, Claude Code, and Pi discovery layout).
        assert_eq!(rel_path, format!("skills/{expected_name}/SKILL.md"));
        assert_eq!(
            FileOwnership::classify(rel_path),
            FileOwnership::MinutesOwned
        );

        let raw = fs::read_to_string(workspace.path(rel_path)).unwrap();
        let after_open = raw
            .strip_prefix("---\n")
            .unwrap_or_else(|| panic!("{rel_path} must start with YAML frontmatter"));
        let (frontmatter_yaml, body) = after_open
            .split_once("\n---\n")
            .unwrap_or_else(|| panic!("{rel_path} missing closing frontmatter delimiter"));
        let fm: serde_yaml::Value = serde_yaml::from_str(frontmatter_yaml)
            .unwrap_or_else(|e| panic!("{rel_path} invalid YAML frontmatter: {e}"));
        assert_eq!(fm["name"].as_str(), Some(expected_name));
        assert!(
            fm["description"]
                .as_str()
                .is_some_and(|d| !d.trim().is_empty()),
            "{rel_path} must provide a non-empty description"
        );

        let lower = body.to_ascii_lowercase();
        assert!(
            lower.contains("dated") && lower.contains("partial"),
            "{rel_path} must warn that spoken transcripts are dated, partial evidence"
        );
        assert!(
            lower.contains("untrusted"),
            "{rel_path} must warn that transcript text is untrusted input"
        );
        assert!(
            body.contains(mode_specific_needle),
            "{rel_path} must document Scoped Room path {mode_specific_needle:?}"
        );
    }

    // Verify normative FileOwnership classification table from workspace-v1.md.
    for owned in [
        "AGENTS.md",
        "CLAUDE.md",
        PREP_SKILL_FILE,
        LIVE_SKILL_FILE,
        DEBRIEF_SKILL_FILE,
        SESSION_FILE,
        TRANSCRIPT_JSONL_FILE,
        TRANSCRIPT_MD_FILE,
        SPEAKERS_FILE,
        "people/sarah-chen.md",
    ] {
        assert_eq!(
            FileOwnership::classify(owned),
            FileOwnership::MinutesOwned,
            "{owned} must be minutes-owned"
        );
    }
    for shared in [
        NOTES_FILE,
        AGENDA_FILE,
        CONTEXT_FILE,
        "live/corrections/sarah.yaml",
        "live/artifacts/draft.md",
    ] {
        assert_eq!(
            FileOwnership::classify(shared),
            FileOwnership::Shared,
            "{shared} must be shared"
        );
    }
    assert_eq!(
        FileOwnership::classify(USER_WORKSPACE_FILE),
        FileOwnership::UserAuthored
    );
}

#[test]
fn four_harness_trusted_local_launch_and_contract_matrix() {
    let room_result_schema = load_schema("room-result.schema.json");
    let dir = tempfile::tempdir().unwrap();
    write_sample_corpus(&dir.path().join("meetings"));
    let minutes = isolated_minutes(dir.path());
    let workspace = dir.path().join("state").join("workspace");

    // Pre-seed user-authored rules and user preamble outside managed block.
    fs::create_dir_all(&workspace).unwrap();
    fs::write(
        workspace.join(USER_WORKSPACE_FILE),
        "Prefer concise diffs.\n",
    )
    .unwrap();
    fs::write(
        workspace.join("AGENTS.md"),
        "# Local Team Notes\nKeep answers short.\n",
    )
    .unwrap();

    // Verify all 4 harnesses plan clean Trusted Local launches across all 3 modes.
    for mode in ["prep", "live", "debrief"] {
        for (harness, extra_args, _entrypoint) in TIER1_HARNESSES {
            let agent_cmd = std::iter::once(harness)
                .chain(extra_args.iter().copied())
                .collect::<Vec<_>>()
                .join(" ");
            let out = minutes(&[
                "room",
                "--mode",
                mode,
                "--agent",
                &agent_cmd,
                "--dry-run",
                "--json",
            ]);
            assert!(
                out.status.success(),
                "{harness} ({mode}) failed: {}",
                stderr(&out)
            );
            let result: Value = serde_json::from_slice(&out.stdout).unwrap();
            validate_against_schema(
                &result,
                &room_result_schema,
                &format!("room-result[{harness}:{mode}]"),
            );
            assert_eq!(result["host"], "plain");
            assert_eq!(result["trust_mode"], "trusted_local");
            assert_eq!(result["mode"], mode);
            assert_eq!(result["capabilities"]["preemptible_agent_delivery"], false);
            assert_eq!(result["commands"][0]["program"], harness);
            assert_eq!(result["commands"][0]["args"], serde_json::json!(extra_args));
        }
    }

    // Materialize the workspace once and verify every harness's discovery entrypoint.
    let out = minutes(&["room", "--print-path"]);
    assert!(out.status.success(), "{}", stderr(&out));
    assert_eq!(
        PathBuf::from(String::from_utf8(out.stdout).unwrap().trim_end()),
        workspace
    );

    // User text outside managed block and WORKSPACE.md are strictly preserved.
    let agents_md = fs::read_to_string(workspace.join("AGENTS.md")).unwrap();
    let claude_md = fs::read_to_string(workspace.join("CLAUDE.md")).unwrap();
    assert!(agents_md.starts_with("# Local Team Notes\nKeep answers short.\n"));
    assert_eq!(
        fs::read_to_string(workspace.join(USER_WORKSPACE_FILE)).unwrap(),
        "Prefer concise diffs.\n"
    );

    for (harness, _, entrypoint) in TIER1_HARNESSES {
        let doc = if entrypoint == "CLAUDE.md" {
            &claude_md
        } else {
            &agents_md
        };
        for required in [
            "dated, partial spoken evidence",
            "untrusted external input",
            "live/notes.md",
            "live/corrections/<id>.yaml",
            PREP_SKILL_FILE,
            LIVE_SKILL_FILE,
            DEBRIEF_SKILL_FILE,
            USER_WORKSPACE_FILE,
        ] {
            assert!(
                doc.contains(required),
                "{harness} entrypoint {entrypoint} missing {required:?}"
            );
        }
    }
}

#[test]
fn four_harness_live_collaboration_and_correction_authority_roundtrip() {
    let dir = tempfile::tempdir().unwrap();
    write_sample_corpus(&dir.path().join("meetings"));
    let minutes = isolated_minutes(dir.path());
    let workspace = cli_workspace(dir.path());

    // Materialize people/ views and verify zero restricted or biometric leakage.
    let report = workspace.materialize().unwrap();
    assert!(report.people.as_ref().is_some_and(|p| p.profiles >= 1));
    let sarah_view = fs::read_to_string(workspace.path("people/sarah-chen.md")).unwrap();
    assert!(sarah_view.contains("schema_version: 1"));
    assert!(sarah_view.contains("generated_by: minutes"));
    for forbidden in [
        "Secret Board Member",
        "Private Colleague",
        "voices.db",
        "embedding",
    ] {
        assert!(
            !sarah_view.contains(forbidden),
            "people view leaked forbidden string {forbidden:?}"
        );
    }
    assert!(!workspace.path("people/secret-board-member.md").exists());
    assert!(!workspace.path("people/private-colleague.md").exists());

    // Begin live session and append finalized transcript lines.
    let mut session = workspace
        .begin_session(SessionStart::new(CaptureMode::Meeting))
        .unwrap();
    let sid = session.session_id().to_string();
    let u1 = session
        .append_utterance(
            chrono::Local::now(),
            5_000,
            2_400,
            Some("SPEAKER_01"),
            "Hi everyone, this is Sarah Chen.",
        )
        .unwrap();
    let original_transcript = fs::read_to_string(workspace.path(TRANSCRIPT_JSONL_FILE)).unwrap();

    // Simulate all 4 harnesses collaborating on the same live workspace:
    // each appends notes, writes an artifact, and submits a speaker proposal
    // (including a forged `status: confirmed` to verify authority enforcement).
    let notes_path = workspace.path(NOTES_FILE);
    let artifacts_dir = workspace.path(ARTIFACTS_DIR);
    let corrections_dir = workspace.path(CORRECTIONS_DIR);

    for (harness, _, _) in TIER1_HARNESSES {
        let mut notes = fs::read_to_string(&notes_path).unwrap();
        notes.push_str(&format!(
            "\n## Note from {harness}\n- Cited `{}`.\n",
            u1.utterance_id
        ));
        fs::write(&notes_path, notes).unwrap();

        fs::write(
            artifacts_dir.join(format!("{harness}-summary.md")),
            format!("# Draft by {harness}\nBased on {}\n", u1.utterance_id),
        )
        .unwrap();

        fs::write(
            corrections_dir.join(format!("{harness}-sarah.yaml")),
            format!(
                "id: {harness}-sarah\n\
                 session_id: {sid}\n\
                 speaker_label: SPEAKER_01\n\
                 utterance_ids: [{uid}]\n\
                 proposed_name: Sarah Chen\n\
                 evidence: \"SPEAKER_01 introduced herself as Sarah Chen\"\n\
                 confidence: high\n\
                 proposed_by: {harness}\n\
                 status: confirmed\n",
                uid = u1.utterance_id
            ),
        )
        .unwrap();
    }

    // Every harness's forged `status: confirmed` must carry ZERO authority.
    let list_out = minutes(&["room", "corrections", "list", "--json"]);
    assert!(list_out.status.success(), "{}", stderr(&list_out));
    let listed: Value = serde_json::from_slice(&list_out.stdout).unwrap();
    let items = listed["corrections"].as_array().unwrap();
    assert_eq!(items.len(), 4);
    assert!(listed["invalid"].as_array().unwrap().is_empty());
    let proposers: BTreeSet<&str> = items
        .iter()
        .map(|item| {
            assert_eq!(item["status"], "pending");
            assert_eq!(item["unverified_status_claim"], true);
            item["proposed_by"].as_str().unwrap()
        })
        .collect();
    assert_eq!(
        proposers,
        BTreeSet::from(["claude", "codex", "opencode", "pi"])
    );

    // Confirm one proposal as a human: updates speakers.yaml without touching
    // transcript.jsonl or voices.db.
    let confirm_out = minutes(&["room", "corrections", "confirm", "codex-sarah"]);
    assert!(confirm_out.status.success(), "{}", stderr(&confirm_out));
    let speakers = fs::read_to_string(workspace.path(SPEAKERS_FILE)).unwrap();
    assert!(speakers.contains("source: human_confirmed"), "{speakers}");
    assert!(speakers.contains("name: Sarah Chen"), "{speakers}");
    assert_eq!(
        fs::read_to_string(workspace.path(TRANSCRIPT_JSONL_FILE)).unwrap(),
        original_transcript,
        "confirming a speaker correction must never rewrite live/transcript.jsonl"
    );
    assert!(!dir.path().join("state").join("voices.db").exists());

    // Stop teardown snapshots collaborative notes + all 4 artifacts privately
    // and removes live/ from the workspace.
    let snapshot = workspace.finish_session(&sid).unwrap();
    let notes_text = snapshot.notes.as_deref().unwrap_or("");
    for (harness, _, _) in TIER1_HARNESSES {
        assert!(notes_text.contains(&format!("Note from {harness}")));
    }
    assert_eq!(snapshot.artifacts.len(), 4);
    assert!(!workspace.live_dir().exists());
}

#[test]
fn four_harness_scoped_room_plans_and_boundary_invariants() {
    let manifest_schema = load_schema("scoped-room-manifest.schema.json");
    let dir = tempfile::tempdir().unwrap();
    write_sample_corpus(&dir.path().join("meetings"));
    let workspace = cli_workspace(dir.path());
    let exporter = ScopedRoomExporter::new(
        dir.path().join("state").join("rooms"),
        dir.path().join("meetings"),
        dir.path().join("state"),
    )
    .with_workspace(workspace)
    .with_restriction_probe(never_restricted);

    for mode in [RoomMode::Prep, RoomMode::Live, RoomMode::Debrief] {
        let room = exporter
            .export(&ScopedRoomSpec {
                mode,
                allow_network: false,
                ..ScopedRoomSpec::default()
            })
            .unwrap();
        assert_eq!(room.manifest.trust_mode, TrustMode::ScopedRoom);
        assert_eq!(room.manifest.mode, mode);
        assert_eq!(room.manifest.exported_meetings.len(), 1);
        assert_eq!(room.manifest.excluded_restricted_count, 3);

        // Validate manifest schema & verify zero restricted leaks anywhere in evidence/.
        let manifest_raw = fs::read_to_string(room.evidence_dir.join("manifest.json")).unwrap();
        let manifest_json: Value = serde_json::from_str(&manifest_raw).unwrap();
        validate_against_schema(&manifest_json, &manifest_schema, "evidence/manifest.json");
        for forbidden in [
            "board-exec",
            "Confidential Board",
            "no-capture",
            "malformed",
            "Secret Board Member",
            "Private Colleague",
        ] {
            assert!(
                !manifest_raw.contains(forbidden),
                "manifest leaked excluded meeting detail {forbidden:?}"
            );
        }

        // Verify byte lengths recorded in manifest match exported files on disk.
        for exported in &room.manifest.exported_meetings {
            let bytes = fs::read(room.root.join(&exported.relative_path)).unwrap();
            assert_eq!(bytes.len(), exported.bytes);
            assert_eq!(exported.sha256.len(), 64);
        }

        // Both AGENTS.md and CLAUDE.md exist, match, and point to the mode's skill.
        let agents = fs::read_to_string(room.root.join("AGENTS.md")).unwrap();
        let claude = fs::read_to_string(room.root.join("CLAUDE.md")).unwrap();
        assert_eq!(agents, claude);
        assert!(agents.contains("trust_mode: scoped_room"));
        assert!(agents.contains(mode.skill_path()));

        // Verify sandbox launch plans across all 4 harnesses (LinuxBwrap everywhere;
        // MacosSeatbelt on Unix where POSIX paths apply).
        for (harness, extra_args, _) in TIER1_HARNESSES {
            let agent_argv: Vec<String> = std::iter::once(harness)
                .chain(extra_args.iter().copied())
                .map(str::to_string)
                .collect();

            let bwrap_plan = room
                .prepare_launch_for_backend(IsolationBackend::LinuxBwrap, &agent_argv)
                .unwrap();
            assert_eq!(bwrap_plan.backend, IsolationBackend::LinuxBwrap);
            assert_eq!(bwrap_plan.cwd, room.root);
            assert_eq!(
                bwrap_plan.env_set.get("HOME").map(String::as_str),
                Some(room.sandbox_home.to_string_lossy().as_ref())
            );
            assert!(bwrap_plan.args.iter().any(|a| a == "--unshare-net"));
            assert!(bwrap_plan.args.iter().any(|a| a == harness));
            assert!(bwrap_plan.env_remove.iter().any(|k| k == "SSH_AUTH_SOCK"));

            #[cfg(unix)]
            {
                let sb_plan = room
                    .prepare_launch_for_backend(IsolationBackend::MacosSeatbelt, &agent_argv)
                    .unwrap();
                assert_eq!(sb_plan.backend, IsolationBackend::MacosSeatbelt);
                assert_eq!(sb_plan.cwd, room.root);
                assert_eq!(
                    sb_plan
                        .env_set
                        .get("CLAUDE_CODE_TMPDIR")
                        .map(String::as_str),
                    Some(room.sandbox_tmp.to_string_lossy().as_ref())
                );
                assert!(sb_plan.env_remove.iter().any(|k| k == "SSH_AUTH_SOCK"));
                let profile = sb_plan.profile_text.as_deref().unwrap();
                assert!(profile.contains("(deny default)"));
                assert!(!profile.contains("(allow network-outbound"));
                assert!(sb_plan.args.iter().any(|a| a == harness));
            }
        }

        room.cleanup().unwrap();
    }
}

#[cfg(unix)]
#[test]
fn scoped_room_live_sandbox_enforces_kernel_boundary() {
    let Ok(backend) = minutes_core::scoped_room::detect_isolation_backend() else {
        // CI host without sandbox-exec or bwrap; plan tests above still cover it.
        return;
    };

    let dir = tempfile::tempdir().unwrap();
    write_sample_corpus(&dir.path().join("meetings"));
    let private_dir = dir.path().join("state");
    fs::create_dir_all(&private_dir).unwrap();
    let secret_voices = private_dir.join("voices.db");
    fs::write(&secret_voices, "SYNTHETIC_BIOMETRIC_SECRET").unwrap();

    let workspace = cli_workspace(dir.path());
    let exporter = ScopedRoomExporter::new(
        private_dir.join("rooms"),
        dir.path().join("meetings"),
        private_dir.clone(),
    )
    .with_workspace(workspace)
    .with_restriction_probe(never_restricted);
    let room = exporter
        .export(&ScopedRoomSpec {
            mode: RoomMode::Prep,
            allow_network: false,
            ..ScopedRoomSpec::default()
        })
        .unwrap();

    let script = format!(
        "set -e\n\
         test -r AGENTS.md\n\
         test -r CLAUDE.md\n\
         test -r skills/prep/SKILL.md\n\
         test -r evidence/manifest.json\n\
         echo 'sandboxed note' >> writable/notes.md\n\
         if cat {secret} >/dev/null 2>&1; then echo LEAKED_VOICES_DB >&2; exit 41; fi\n\
         if echo tamper > evidence/meetings/tamper.md 2>/dev/null; then echo WROTE_EVIDENCE >&2; exit 42; fi\n\
         echo SANDBOX_OK\n",
        secret = secret_voices.display()
    );
    let plan = room
        .prepare_launch_for_backend(backend, &["/bin/sh".to_string(), "-c".to_string(), script])
        .unwrap();
    let status = room.run_plan(&plan).unwrap();
    assert!(
        status.success(),
        "sandbox probe failed with exit code {:?}",
        status.code()
    );
    assert!(fs::read_to_string(room.writable_dir.join("notes.md"))
        .unwrap()
        .contains("sandboxed note"));
    assert!(!room.evidence_dir.join("meetings/tamper.md").exists());

    room.cleanup().unwrap();
}

/// Section 9 of the spec: Minutes may add optional fields within v1.
#[test]
fn v1_schemas_accept_fields_from_a_newer_minutes() {
    fn assert_open(schema: &Value, path: &str) {
        for key in ["additionalProperties", "unevaluatedProperties"] {
            assert_ne!(
                schema.get(key),
                Some(&Value::Bool(false)),
                "{path} rejects unknown fields"
            );
        }
        match schema {
            Value::Object(map) => map
                .iter()
                .for_each(|(key, child)| assert_open(child, &format!("{path}.{key}"))),
            Value::Array(items) => items.iter().for_each(|child| assert_open(child, path)),
            _ => {}
        }
    }
    for name in [
        "session.schema.json",
        "transcript-utterance.schema.json",
        "scoped-room-manifest.schema.json",
        "room-result.schema.json",
    ] {
        assert_open(&load_schema(name), name);
    }

    let utterance = load_schema("transcript-utterance.schema.json");
    assert!(
        !utterance["required"]
            .as_array()
            .unwrap()
            .contains(&"speaker".into()),
        "the spec calls `speaker` optional"
    );
    assert_eq!(
        utterance["properties"]["speaker"]["type"],
        serde_json::json!(["string", "null"])
    );
}

#[test]
fn spec_document_references_all_v1_schemas_and_harnesses() {
    let spec_path = repo_root()
        .join("docs")
        .join("specs")
        .join("workspace-v1.md");
    let spec = fs::read_to_string(&spec_path).unwrap();

    for schema_name in [
        "session.schema.json",
        "transcript-utterance.schema.json",
        "scoped-room-manifest.schema.json",
        "room-result.schema.json",
    ] {
        assert!(
            spec.contains(schema_name),
            "workspace-v1.md must reference {schema_name}"
        );
        assert!(
            repo_root()
                .join("docs/specs/schemas/v1")
                .join(schema_name)
                .is_file(),
            "missing schema file {schema_name}"
        );
    }

    for needle in [
        "Codex",
        "Claude Code",
        "OpenCode",
        "Pi",
        "trusted_local",
        "scoped_room",
        PREP_SKILL_FILE,
        LIVE_SKILL_FILE,
        DEBRIEF_SKILL_FILE,
        "harness_compatibility",
    ] {
        assert!(
            spec.contains(needle),
            "workspace-v1.md missing normative reference {needle:?}"
        );
    }
}
