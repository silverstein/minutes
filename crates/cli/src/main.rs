use anyhow::{Context, Result};
use chrono::{Local, TimeZone};
use clap::{Parser, Subcommand};
use minutes_core::apple_speech::{
    self, AppleSpeechBenchmarkArtifactPaths, AppleSpeechBenchmarkRequest,
};
use minutes_core::autoresearch::{
    self, DecodeHintEvalArtifactPaths, DecodeHintEvalComparisonArtifactPaths,
    DecodeHintEvalComparisonRequest, DecodeHintEvalOptions, DecodeHintEvalRequest,
};
use minutes_core::capture::RecordingIntent;
use minutes_core::config::{ConsentMode, VALID_PARAKEET_MODELS};
use minutes_core::markdown::ConsentBasis;
use minutes_core::parakeet;
use minutes_core::{CaptureMode, Config, ContentType};
use serde::{Deserialize, Serialize};

mod dashboard;
mod demo_data;
mod doc_cli;
mod doc_review;
#[cfg_attr(not(feature = "whisper"), allow(dead_code))]
mod program_resume;
mod program_status;
mod room;
#[cfg_attr(not(feature = "whisper"), allow(dead_code))]
mod transcript_follow;
mod voice;
use std::io::{BufRead, BufReader, IsTerminal, Read, Write};
use std::path::{Path, PathBuf};
use std::time::Duration;

/// Bundled native Silero VAD weights for parakeet.cpp's `--vad` path.
const PARAKEET_NATIVE_VAD_WEIGHTS: &[u8] =
    include_bytes!("../assets/parakeet/silero_vad_v5.safetensors");

#[derive(Serialize)]
struct AutomationRunRecord {
    kind: String,
    status: String,
    output_path: String,
    delivery_target: Option<String>,
    delivery_payload_path: Option<String>,
    generated_at: String,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct JsonMeta {
    schema_version: u32,
    generated_at: String,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct JsonEnvelope<T: Serialize> {
    ok: bool,
    command: String,
    data: T,
    meta: JsonMeta,
}

#[derive(Serialize)]
struct TranscribeSegmentOutput {
    start: f64,
    end: f64,
    text: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    speaker: Option<String>,
}

#[derive(Serialize)]
struct TranscribeOutput {
    text: String,
    language: String,
    segments: Vec<TranscribeSegmentOutput>,
    duration_ms: u64,
    #[serde(skip_serializing_if = "Option::is_none")]
    doubt: Option<minutes_core::acoustic_doubt::DoubtReport>,
}

#[derive(Serialize)]
struct ContextSummaryOutput {
    session: Option<minutes_core::context_store::ContextSession>,
    links: Vec<minutes_core::context_store::ContextLink>,
    events: Vec<minutes_core::context_store::ContextEvent>,
    top_apps: Vec<ContextCount>,
    top_windows: Vec<ContextCount>,
    window: ContextWindow,
    #[serde(skip_serializing_if = "Option::is_none")]
    source_authorization: Option<ContextSourceAuthorization>,
}

#[derive(Serialize)]
struct ContextSearchOutput {
    results: Vec<minutes_core::context_store::ContextEvent>,
    #[serde(skip_serializing_if = "Option::is_none")]
    source_authorization: Option<ContextSourceAuthorization>,
}

#[derive(Serialize)]
struct ContextMomentOutput {
    session: Option<minutes_core::context_store::ContextSession>,
    links: Vec<minutes_core::context_store::ContextLink>,
    events: Vec<minutes_core::context_store::ContextEvent>,
    window: ContextWindow,
    #[serde(skip_serializing_if = "Option::is_none")]
    source_authorization: Option<ContextSourceAuthorization>,
}

#[derive(Debug, Clone, Serialize)]
struct ContextSourceAuthorization {
    session_id: String,
    path: String,
    sha256: String,
}

#[derive(Serialize)]
struct ContextScreenOutput {
    #[serde(flatten)]
    result: minutes_core::context_store::ScreenContextResult,
    #[serde(skip_serializing_if = "Option::is_none")]
    source_authorization: Option<ContextSourceAuthorization>,
}

#[derive(Serialize)]
struct ContextWindow {
    start: String,
    end: String,
}

#[derive(Serialize)]
struct ContextCount {
    name: String,
    count: usize,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
#[cfg(feature = "parakeet")]
struct ParakeetHelperEnvelope<T: Serialize> {
    ok: bool,
    command: String,
    #[serde(flatten)]
    transcript: T,
    meta: JsonMeta,
}

fn json_meta() -> JsonMeta {
    JsonMeta {
        schema_version: 1,
        generated_at: Local::now().to_rfc3339(),
    }
}

fn json_envelope<T: Serialize>(command: &str, data: T) -> JsonEnvelope<T> {
    JsonEnvelope {
        ok: true,
        command: command.into(),
        data,
        meta: json_meta(),
    }
}

#[cfg(feature = "parakeet")]
fn parakeet_helper_envelope<T: Serialize>(
    command: &str,
    transcript: T,
) -> ParakeetHelperEnvelope<T> {
    ParakeetHelperEnvelope {
        ok: true,
        command: command.into(),
        transcript,
        meta: json_meta(),
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum InterruptAction {
    Continue,
    ForceExit(i32),
}

fn handle_graceful_interrupt_with_shutdown(
    stop_flag: &std::sync::atomic::AtomicBool,
    first_message: &str,
    shutdown: impl Fn(),
) -> InterruptAction {
    use std::sync::atomic::Ordering;

    shutdown();
    if stop_flag.load(Ordering::Relaxed) {
        eprintln!("\nForce quit.");
        InterruptAction::ForceExit(1)
    } else {
        eprintln!("\n{}", first_message);
        stop_flag.store(true, Ordering::Relaxed);
        InterruptAction::Continue
    }
}

fn handle_graceful_interrupt(
    stop_flag: &std::sync::atomic::AtomicBool,
    first_message: &str,
) -> InterruptAction {
    handle_graceful_interrupt_with_shutdown(stop_flag, first_message, || {
        minutes_core::parakeet_sidecar::shutdown_global_parakeet_sidecar();
    })
}

fn install_parakeet_panic_hook() {
    let previous = std::panic::take_hook();
    std::panic::set_hook(Box::new(move |panic_info| {
        minutes_core::parakeet_sidecar::shutdown_global_parakeet_sidecar();
        previous(panic_info);
    }));
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct RecordingConsent {
    basis: ConsentBasis,
    notice: Option<String>,
    reminder: Option<String>,
    warning: Option<String>,
}

fn parse_recording_consent_basis(raw: &str) -> Result<ConsentBasis> {
    raw.parse::<ConsentBasis>()
        .map_err(|error| anyhow::anyhow!("{}", error))
}

fn default_recording_consent_basis(config: &Config) -> Result<Option<ConsentBasis>> {
    config
        .consent
        .default_basis
        .as_deref()
        .map(parse_recording_consent_basis)
        .transpose()
}

fn prepare_recording_consent(
    config: &Config,
    consent_arg: Option<&str>,
    consent_notice: Option<&str>,
    stdin_is_tty: bool,
    prompt_for_consent: impl FnOnce() -> Result<bool>,
) -> Result<RecordingConsent> {
    let resolved_basis = if let Some(raw_basis) = consent_arg {
        Some(parse_recording_consent_basis(raw_basis)?)
    } else {
        default_recording_consent_basis(config)?
    };
    let explicit_notice = consent_notice
        .map(str::trim)
        .filter(|notice| !notice.is_empty())
        .map(str::to_string);

    match config.consent.mode {
        ConsentMode::Off => Ok(RecordingConsent {
            basis: resolved_basis.unwrap_or(ConsentBasis::Unattested),
            notice: explicit_notice,
            reminder: None,
            warning: None,
        }),
        ConsentMode::Remind => Ok(RecordingConsent {
            basis: resolved_basis.unwrap_or(ConsentBasis::Unattested),
            notice: explicit_notice,
            reminder: Some(config.recording_disclosure()),
            warning: None,
        }),
        ConsentMode::Require if !stdin_is_tty => Ok(RecordingConsent {
            basis: resolved_basis.unwrap_or(ConsentBasis::Unattested),
            notice: explicit_notice,
            reminder: Some(config.recording_disclosure()),
            warning: Some(
                "consent gate skipped: non-interactive session; recording as unattested".into(),
            ),
        }),
        ConsentMode::Require => {
            if let Some(basis) = resolved_basis {
                return Ok(RecordingConsent {
                    basis,
                    notice: explicit_notice,
                    reminder: None,
                    warning: None,
                });
            }
            if prompt_for_consent()? {
                Ok(RecordingConsent {
                    basis: ConsentBasis::VerbalAllParties,
                    notice: explicit_notice,
                    reminder: None,
                    warning: None,
                })
            } else {
                anyhow::bail!(
                    "Recording not started. Pass --consent <basis> or set [consent] mode = \"remind\" to use a reminder instead."
                );
            }
        }
    }
}

fn prompt_for_recording_consent() -> Result<bool> {
    eprint!("Has everyone present been notified and do they consent? [y/N] ");
    std::io::stderr().flush()?;
    let mut input = String::new();
    std::io::stdin().read_line(&mut input)?;
    Ok(matches!(
        input.trim().to_ascii_lowercase().as_str(),
        "y" | "yes"
    ))
}

/// minutes — conversation memory for AI assistants.
/// Your meetings, ideas, and voice notes — locally owned, with policy-aware AI search.
#[derive(Parser)]
#[command(
    name = "minutes",
    version,
    long_version = concat!(
        env!("CARGO_PKG_VERSION"),
        "\nhttps://github.com/silverstein/minutes/releases/tag/v",
        env!("CARGO_PKG_VERSION"),
    ),
    about,
    long_about = None,
)]
struct Cli {
    /// Enable verbose output (debug logs to stderr)
    #[arg(short, long, global = true)]
    verbose: bool,

    #[command(subcommand)]
    command: Commands,
}

#[derive(Subcommand)]
enum Commands {
    /// Recover a native WAV/RF64/BW64 stem into lossless, processable WAV parts
    RecoverStem {
        /// Original stem file (preserved unchanged)
        path: PathBuf,
        /// New output directory; existing directories are refused
        #[arg(long)]
        output_dir: PathBuf,
        /// Duration of each part, at most four hours
        #[arg(long, default_value_t = 3600)]
        chunk_secs: u64,
    },
    /// Start recording audio (foreground process, Ctrl-C or `minutes stop` to finish)
    Record(Box<RecordArgs>),

    /// Toggle microphone mute for an active dual-source recording. System
    /// audio continues capturing; only the mic stream is silenced.
    MicToggle {
        /// Force a specific state instead of toggling. Use "on" to mute
        /// or "off" to unmute; omit to flip the current state.
        #[arg(long, value_parser = ["on", "off"])]
        state: Option<String>,
    },

    /// Toggle recording on or off from a single keybind. Starts a detached
    /// `minutes record` when idle; stops the active recording or live
    /// transcript otherwise. Designed for compositor keybinds on Wayland,
    /// where the compositor owns global shortcuts (Hyprland `bind`, GNOME
    /// custom shortcuts, KDE shortcuts).
    ToggleRecording {
        /// Mode to start in: "meeting" (default) or "quick-thought" spawn
        /// `minutes record --mode <mode>`; "live" spawns `minutes live`
        /// instead. Stopping works the same for every mode.
        #[arg(long, default_value = "meeting", value_parser = ["meeting", "quick-thought", "live"])]
        mode: String,
    },

    /// Toggle dictation on or off from a single keybind. Starts a detached
    /// `minutes dictate` when idle; stops an active dictation session
    /// otherwise. Designed for compositor keybinds on Wayland, where the
    /// compositor owns global shortcuts.
    ToggleDictation,

    /// Add a note to the current recording
    Note {
        /// The note text
        text: String,

        /// Annotate an existing meeting file instead of the current recording
        #[arg(short, long)]
        meeting: Option<PathBuf>,
    },

    /// Talk to Minutes by voice: a spoken assistant over your meeting memory (RFC 0007).
    /// Requires `[voice_live] enabled = true`, `allow_cloud = true`, and the provider API key
    /// in the environment variable named by `api_key_env` (default GEMINI_API_KEY).
    #[cfg(feature = "voice-live")]
    Talk {
        /// Local checkpoint shell only: no microphone, provider, credentials or agents.
        #[arg(long, conflicts_with_all = ["ptt", "open_mic", "device", "mute"])]
        local_work: bool,

        /// Push-to-talk: press Enter to start talking and Enter again to stop.
        /// The default on platforms without echo cancellation, because open mic
        /// there hears the assistant through the speakers and interrupts itself.
        #[arg(long)]
        ptt: bool,

        /// Open mic using the provider's voice activity detection. The default
        /// on macOS. Elsewhere it needs headphones.
        #[arg(long = "open-mic", conflicts_with = "ptt")]
        open_mic: bool,

        /// Audio input device name. Use `minutes devices` to list available devices.
        /// Overrides the [recording] device setting in config.toml.
        #[arg(short = 'D', long)]
        device: Option<String>,

        /// Do not play the assistant's speech; print transcripts only.
        #[arg(long)]
        mute: bool,

        /// Print every session event except audio levels as one JSON object per line.
        #[arg(long)]
        json: bool,
    },

    /// Stop recording and process the audio
    Stop {
        /// Stop a CLI-owned dictation instead of stopping a recording.
        #[arg(long)]
        dictation: bool,
    },

    /// Start or stop a no-capture sensitive meeting
    Sensitive {
        #[command(subcommand)]
        action: SensitiveAction,
    },

    /// Keep a recording alive (reset auto-stop timers)
    Extend,

    /// Hidden worker that processes queued jobs.
    #[command(hide = true)]
    ProcessQueue,

    /// Hidden capability bridge for one bounded restricted-override audit line.
    #[command(hide = true)]
    PolicyAudit,

    /// Hidden structured Parakeet helper used by Minutes internals.
    #[command(hide = true)]
    ParakeetHelper {
        #[arg(long)]
        binary: String,
        #[arg(long)]
        model_path: PathBuf,
        #[arg(long)]
        audio_path: PathBuf,
        #[arg(long)]
        vocab_path: PathBuf,
        #[arg(long)]
        model_id: String,
        #[arg(long, default_value_t = false)]
        gpu: bool,
        /// Run parakeet in fp16 mode. Mirrors the `--fp16` flag forwarded by
        /// `transcribe::transcribe_with_parakeet` when
        /// `transcription.parakeet_fp16` is enabled — without this flag the
        /// helper invocation fails clap parsing every utterance and the
        /// caller silently falls back to spawning parakeet directly. See
        /// issue #163.
        #[arg(long, default_value_t = false)]
        fp16: bool,
        #[arg(long)]
        vad_path: Option<PathBuf>,
        #[arg(long, default_value_t = 0.5)]
        vad_threshold: f32,
    },

    /// Hidden Parakeet benchmark for helper-vs-direct comparisons.
    #[command(hide = true)]
    ParakeetBenchmark {
        #[arg(long)]
        binary: String,
        #[arg(long)]
        model_path: PathBuf,
        #[arg(long)]
        audio_path: PathBuf,
        #[arg(long)]
        vocab_path: PathBuf,
        #[arg(long)]
        model_id: String,
        #[arg(long, default_value_t = false)]
        gpu: bool,
        #[arg(long)]
        vad_path: Option<PathBuf>,
        #[arg(long, default_value_t = 0.5)]
        vad_threshold: f32,
    },

    /// Hidden preflight for call-aware recording start decisions.
    #[command(hide = true)]
    PreflightRecord {
        #[arg(long, default_value = "meeting", value_parser = ["meeting", "quick-thought"])]
        mode: String,

        #[arg(long, default_value = "auto", value_parser = ["auto", "memo", "room", "call"])]
        intent: String,

        #[arg(long)]
        allow_degraded: bool,

        #[arg(long)]
        json: bool,
    },

    /// Hidden, atomic fail-closed status bridge for trusted consumers.
    #[command(hide = true)]
    KnowledgeStatus {
        #[arg(long)]
        json: bool,
    },

    /// Hidden, strict startup bridge for Recall/MCP agent readiness.
    #[command(hide = true)]
    AgentReadiness {
        #[arg(long)]
        json: bool,
    },

    /// Hidden, strict bridge for the authoritative live meeting root.
    #[command(hide = true)]
    MeetingsRoot {
        #[arg(long)]
        json: bool,
    },

    /// Experimental local-first research loops for maintainers.
    #[command(hide = true)]
    Autoresearch {
        #[command(subcommand)]
        action: AutoresearchAction,
    },

    /// Evaluate Apple's SpeechAnalyzer stack on macOS.
    AppleSpeech {
        #[command(subcommand)]
        action: AppleSpeechAction,
    },

    /// Local semantic search: find meetings by meaning (EmbeddingGemma 2,
    /// run locally). Restricted meetings are never indexed.
    Semantic {
        #[command(subcommand)]
        action: SemanticAction,
    },

    /// Print Minutes CLI capabilities as JSON for MCP feature detection.
    ///
    /// Emits a stable schema describing what this CLI build supports. The
    /// MCP server probes this at boot (see #183 phase 2) and uses the
    /// feature flags to decide which tools to expose without comparing
    /// version strings.
    Capabilities {
        /// Output raw JSON instead of human-readable text
        #[arg(long)]
        json: bool,
    },

    /// Check if a recording is in progress
    Status,

    /// Inspect background processing jobs
    Jobs {
        /// Include completed and failed jobs
        #[arg(long)]
        all: bool,

        /// Output raw JSON instead of formatted text
        #[arg(long)]
        json: bool,

        /// Maximum number of jobs to return
        #[arg(short, long, default_value = "10")]
        limit: usize,
    },

    /// Show effective Minutes paths from the loaded config
    Paths {
        /// Output raw JSON instead of formatted text
        #[arg(long)]
        json: bool,
    },

    /// Show raw-audio storage and retention policy
    Storage {
        /// Output raw JSON instead of formatted text
        #[arg(long)]
        json: bool,
    },

    /// Preview or apply raw-audio cleanup
    Cleanup {
        /// Delete cleanup candidates. Without this flag, cleanup is preview-only.
        #[arg(long)]
        apply: bool,

        /// Override successful-audio retention window for this run (for example: 14d, 30d)
        #[arg(long, value_name = "DURATION")]
        older_than: Option<String>,

        /// Output raw JSON instead of formatted text
        #[arg(long)]
        json: bool,
    },

    /// Search meeting transcripts and voice memos
    Search(Box<SearchArgs>),

    /// Show open action items across normal meetings (or an explicit audited restricted override)
    Actions {
        /// Filter by assignee name
        #[arg(short, long)]
        assignee: Option<String>,

        /// Include meetings designated `sensitivity: restricted` (excluded
        /// by default). The override is recorded on the event bus.
        #[arg(long)]
        include_restricted: bool,
    },

    /// Flag conflicting decisions, stale commitments, and (with --wiki) drifted wiki citations
    Consistency {
        /// Read this meeting corpus instead of the configured output directory
        #[arg(long)]
        dir: Option<PathBuf>,

        /// Filter stale commitments by owner / person
        #[arg(long)]
        owner: Option<String>,

        /// Flag commitments this many days old or older
        #[arg(long, default_value = "7")]
        stale_after_days: i64,

        /// Lint a user-owned Markdown wiki / memory directory for citation provenance against the meeting corpus
        #[arg(long)]
        wiki: Option<PathBuf>,

        /// Exit with non-zero status if wiki provenance errors or decision conflicts are found
        #[arg(long)]
        fail_on_error: bool,
    },

    /// Build a bounded live-source profile across normal meetings
    Person {
        /// Person / attendee name to profile
        name: String,
    },

    /// Rank relationships from a bounded, process-private projection of authorized meetings
    People {
        /// Confirm that multiple names identify one person
        #[command(subcommand)]
        action: Option<PeopleAction>,

        /// Rebuild and report projection statistics before listing people
        #[arg(long)]
        rebuild: bool,

        /// Output raw JSON instead of formatted table
        #[arg(long)]
        json: bool,

        /// Maximum number of people to show
        #[arg(short, long, default_value = "15")]
        limit: usize,
    },

    /// Manage local names and terms used for future transcripts, search, and graph canonicalization
    Vocabulary {
        #[command(subcommand)]
        action: VocabularyAction,
    },

    /// Show commitments from a bounded, process-private projection of authorized meetings
    Commitments {
        /// Filter by person name or slug
        #[arg(short, long)]
        person: Option<String>,

        /// Output raw JSON
        #[arg(long)]
        json: bool,

        /// Maximum number of commitments to return
        #[arg(short, long, default_value = "10000")]
        limit: usize,
    },

    /// Research a topic across meetings, decisions, and open follow-ups
    Research {
        /// Topic or question to investigate across meetings
        query: String,

        /// Filter by type: meeting or memo
        #[arg(short = 't', long)]
        content_type: Option<String>,

        /// Filter by date (ISO format, e.g., 2026-03-17)
        #[arg(short, long)]
        since: Option<String>,

        /// Filter by attendee / person
        #[arg(short, long)]
        attendee: Option<String>,

        /// Include meetings designated `sensitivity: restricted` (excluded
        /// by default). The override is recorded on the event bus.
        #[arg(long)]
        include_restricted: bool,
    },

    /// List recent meetings and voice memos
    List {
        /// Maximum number of results
        #[arg(short, long, default_value = "10")]
        limit: usize,

        /// Filter by type: meeting or memo
        #[arg(short = 't', long)]
        content_type: Option<String>,

        /// Force a full re-walk + reindex before listing.
        #[arg(long, conflicts_with = "no_sync")]
        sync: bool,

        /// Avoid a forced rebuild while still building a private live-source
        /// projection for this command.
        #[arg(long, conflicts_with = "sync")]
        no_sync: bool,

        /// Include meetings designated `sensitivity: restricted` (excluded
        /// by default). The override is recorded on the event bus.
        #[arg(long)]
        include_restricted: bool,
    },

    /// Export meetings as CSV (to stdout or file)
    Export {
        /// Filter by type: meeting or memo
        #[arg(short = 't', long)]
        content_type: Option<String>,

        /// Write CSV to a file instead of stdout
        #[arg(short, long)]
        output: Option<PathBuf>,
    },

    /// Ingest meetings into the knowledge base (extract facts, update person profiles)
    Ingest {
        /// Path to a normal meeting .md file, or omit to process all normal meetings
        path: Option<PathBuf>,

        /// Process all policy-authorized normal meetings in the output directory
        #[arg(long)]
        all: bool,

        /// Show what would be extracted without writing anything
        #[arg(long)]
        dry_run: bool,
    },

    /// Clean up hallucinated repetitions in existing transcripts
    Clean {
        /// Path to meeting .md file, or "all" to clean all meetings
        meeting: String,

        /// Actually modify the files (default: dry-run showing what would change)
        #[arg(long)]
        apply: bool,
    },

    /// Re-run speaker mapping on an existing meeting (recovery for failed/missing maps)
    RedoSpeakerMapping {
        /// Path to meeting .md file, or a search term to find one
        meeting: String,

        /// Actually write the new speaker map (default: dry-run showing what would change)
        #[arg(long)]
        apply: bool,

        /// Override the summarization engine for this run (e.g. "agent", "ollama", "mistral")
        #[arg(long)]
        engine: Option<String>,

        /// Emit machine-readable JSON instead of human output
        #[arg(long)]
        json: bool,
    },

    /// Re-run the AI pass (summary + derived frontmatter) on an edited meeting or memo
    Resummarize {
        /// Path to a meeting/memo .md file, or a search term to find one
        meeting: String,

        /// Actually write the regenerated content (default: preview — the model IS still invoked)
        #[arg(long)]
        apply: bool,

        /// Wait in this process for a saved quota reset (up to five hours), then run once
        #[arg(long)]
        wait_for_reset: bool,

        /// Override the summarization engine for this run (e.g. "agent", "ollama", "apple")
        #[arg(long)]
        engine: Option<String>,

        /// Apply a template for this run (slug); default is the template recorded in the file
        #[arg(long)]
        template: Option<String>,

        /// With --apply, also re-ingest into the knowledge base (adds a new entry to its append-only log)
        #[arg(long)]
        ingest: bool,

        /// Emit machine-readable JSON instead of human output
        #[arg(long)]
        json: bool,
    },

    /// Process an audio file through the pipeline
    Process(Box<ProcessArgs>),

    /// Transcribe an audio file to text without writing meeting files or summarizing.
    /// Useful for integrations: audio in, transcript (or JSON) out.
    Transcribe {
        /// Audio file (.wav, .m4a, .mp3, .ogg, .webm, .mp4)
        path: PathBuf,

        /// Output a JSON envelope to stdout instead of plain text
        #[arg(long)]
        json: bool,

        /// Transcription language override (e.g. "en", "es"). Uses config value if omitted.
        #[arg(short, long)]
        language: Option<String>,

        /// Run speaker diarization and annotate each segment with a speaker label
        #[arg(long)]
        diarize: bool,

        /// Include acoustic doubt spans + surgical `minutes clip` ranges for high-stakes uncertain moments
        #[arg(long)]
        doubt: bool,
    },

    /// Manage summarization templates (list, show, validate)
    Template {
        #[command(subcommand)]
        cmd: TemplateCmd,
    },

    /// Watch a folder for new audio files and process them automatically
    Watch {
        /// Directory to watch (default: ~/.minutes/inbox/)
        dir: Option<PathBuf>,

        /// Transcription language (e.g. "en", "ur", "es"). Overrides config.toml setting.
        #[arg(short, long)]
        language: Option<String>,
    },

    /// Install speech models; --model selects the Whisper model unless --download-only is set
    Setup {
        /// Whisper model to install and select (base, small, medium, large-v3;
        /// tiny is an explicit low-resource option), with --diarization:
        /// legacy, community-1, or sortformer-ll, or with --enhance:
        /// deepfilternet3 (default), mossformer2-tse, or all. Omit to keep
        /// the configured model.
        #[arg(short, long)]
        model: Option<String>,

        /// Install --model without changing any saved model or engine selection
        #[arg(long, requires = "model", conflicts_with_all = ["vad", "list", "diarization", "enhance", "parakeet", "sherpa", "sherpa_model", "transcribe", "transcribe_dictation", "tinyasr", "tinyasr_pack", "demo"])]
        download_only: bool,

        /// Download only the Silero VAD model(s) into the configured model directory; takes precedence over --model
        #[arg(long)]
        vad: bool,

        /// List available models
        #[arg(long)]
        list: bool,

        /// Download speaker diarization models (~34 MB)
        #[arg(long)]
        diarization: bool,

        /// Download neural speech enhancement / target speaker extraction ONNX models
        #[arg(long)]
        enhance: bool,

        /// Compatibility flag: reports that secure Parakeet transport is unavailable; installs nothing
        #[arg(long)]
        parakeet: bool,

        /// Historical Parakeet model identifier retained for compatibility; currently no download occurs
        #[arg(long, default_value = "tdt-600m")]
        parakeet_model: String,

        /// Download the sherpa-onnx parakeet-v3 model for the opt-in `engine-sherpa` engine (~670 MB)
        #[arg(long)]
        sherpa: bool,

        /// Download and select a verified model for the sherpa engine (~672 MB)
        #[arg(long, value_parser = ["orukeet"], conflicts_with_all = ["sherpa", "transcribe", "transcribe_dictation", "tinyasr", "tinyasr_pack", "parakeet", "model", "vad", "list", "diarization", "enhance", "demo"])]
        sherpa_model: Option<String>,

        /// Download the verified Parakeet v3 Q8_0 GGUF model for `engine = "transcribe"` (~740 MB, CC BY 4.0)
        #[arg(long, conflicts_with_all = ["sherpa", "sherpa_model", "transcribe_dictation", "tinyasr", "tinyasr_pack", "parakeet", "model", "vad", "list", "diarization", "enhance", "demo"])]
        transcribe: bool,

        /// Download the verified Parakeet Unified EN Q8_0 GGUF model for opt-in streaming dictation (~697 MiB, NVIDIA Open Model License)
        #[arg(long, conflicts_with_all = ["sherpa", "sherpa_model", "transcribe", "tinyasr", "tinyasr_pack", "parakeet", "model", "vad", "list", "diarization", "enhance", "demo"])]
        transcribe_dictation: bool,

        /// Download a verified TinyASR multilingual pack for opt-in `engine = "tinyasr"` (~31-38 MiB, Apache-2.0)
        #[arg(long, conflicts_with_all = ["sherpa", "sherpa_model", "transcribe", "transcribe_dictation", "parakeet", "model", "vad", "list", "diarization", "enhance", "demo"])]
        tinyasr: bool,

        /// Curated TinyASR pack ID to install with `--tinyasr` (default: en-es-it-pt)
        #[arg(long, requires = "tinyasr")]
        tinyasr_pack: Option<String>,

        /// Install the bundled 5-meeting fixture corpus for demoing search, graph, and MCP flows
        #[arg(long)]
        demo: bool,
    },

    /// Inspect and clean up legacy persistent QMD state
    Qmd {
        /// Action: status or cleanup
        action: String,

        /// Legacy Minutes-owned collection name to audit and remove
        #[arg(long, default_value = "minutes")]
        collection: String,
    },

    /// Run a file-backed automation primitive (designed for launchd/cron)
    Automate {
        /// Automation kind: weekly-summary or proactive-context
        #[arg(value_parser = ["weekly-summary", "proactive-context"])]
        kind: String,

        /// Write markdown output to this file instead of the default automation-runs directory
        #[arg(short, long)]
        output: Option<PathBuf>,

        /// Optional draft-only delivery payload to generate beside the markdown artifact
        #[arg(long, value_parser = ["slack-json", "email-markdown"])]
        delivery_target: Option<String>,

        /// Output the run record JSON as well
        #[arg(long)]
        json: bool,
    },

    /// Dictate: speak and get text in your clipboard + daily note
    Dictate {
        /// Output to stdout instead of clipboard
        #[arg(long)]
        stdout: bool,

        /// Only write to daily note (no clipboard)
        #[arg(long)]
        note_only: bool,

        /// Transcription language (e.g. "en", "ur", "es"). Overrides config.toml setting.
        #[arg(short, long)]
        language: Option<String>,

        /// Audio input device name. Use `minutes devices` to list available devices.
        /// Overrides the [recording] device setting in config.toml.
        #[arg(short = 'D', long)]
        device: Option<String>,

        /// Check dictation model readiness without opening the microphone.
        #[arg(long, hide = true)]
        preflight: bool,
    },

    /// List available audio input devices
    Devices,

    /// List audio input devices grouped by category (Microphones / System Audio / Virtual)
    Sources,

    /// Install, restart, uninstall, or check the folder watcher as a login service.
    /// `install` is idempotent — run it again after upgrading the binary to point
    /// launchd at the new path. `restart` reloads without rewriting the plist.
    Service {
        /// Action: install, uninstall, restart, or status
        #[arg(value_parser = ["install", "uninstall", "restart", "status"])]
        action: String,
    },

    /// Show recent logs
    Logs {
        /// Show only errors
        #[arg(long)]
        errors: bool,

        /// Number of lines to show
        #[arg(short, long, default_value = "50")]
        lines: usize,
    },

    /// Check system health (model, mic, calendar, disk, watcher)
    Health {
        /// Output raw JSON instead of formatted table
        #[arg(long)]
        json: bool,
    },

    /// Run a demo recording to verify the pipeline works (uses bundled audio, no mic needed)
    Demo {
        /// Seed 5 realistic sample meetings (Snow Crash theme) to try search, people, and actions
        #[arg(long)]
        full: bool,
        /// Remove demo meetings created by --full
        #[arg(long)]
        clean: bool,
        /// Run a cross-meeting query to preview the agent experience without Claude
        #[arg(long)]
        query: bool,
    },

    /// Output the JSON Schema for the meeting frontmatter format
    Schema,

    /// Get a meeting by filename slug or path
    Get {
        /// Filename slug (e.g., "2026-03-17-advisor-call") or full meeting path
        slug: String,

        /// Emit structured JSON with overlay-applied speaker_map instead of raw markdown
        #[arg(long)]
        json: bool,

        /// When used with --json, omit raw_markdown to keep payloads small
        #[arg(long)]
        compact_json: bool,

        /// Include a meeting designated `sensitivity: restricted`. The
        /// override is recorded on the event bus before any bytes are read.
        #[arg(long)]
        include_restricted: bool,
    },

    /// Show recent events from the event log
    Events {
        /// Maximum number of events
        #[arg(short, long, default_value = "50")]
        limit: usize,

        /// Only events with this event_type
        #[arg(long)]
        event_type: Option<String>,

        /// Only events since this date (ISO format)
        #[arg(long)]
        since: Option<String>,

        /// Stream events as newline-delimited JSON and keep waiting for new events
        #[arg(long)]
        follow: bool,

        /// Start after this event sequence cursor
        #[arg(long)]
        since_seq: Option<u64>,
    },

    /// Get private, real-time meeting coaching
    #[command(visible_alias = "coach")]
    Copilot {
        #[command(subcommand)]
        action: CopilotAction,
    },

    /// Append an allowlisted agent.annotation event without mutating meeting markdown
    AgentAnnotate(Box<AgentAnnotateArgs>),

    /// Query structured meeting insights (decisions, commitments, questions)
    Insights {
        /// Filter by insight type: decision, commitment, question
        #[arg(short, long)]
        kind: Option<String>,

        /// Minimum confidence: tentative, inferred, strong, explicit
        #[arg(short, long)]
        confidence: Option<String>,

        /// Filter by participant name (partial match)
        #[arg(short, long)]
        participant: Option<String>,

        /// Only insights since this date (YYYY-MM-DD)
        #[arg(long)]
        since: Option<String>,

        /// Maximum number of results
        #[arg(short, long, default_value = "50")]
        limit: usize,

        /// Only show actionable insights (Strong or Explicit confidence)
        #[arg(short, long)]
        actionable: bool,
    },

    /// Query meeting-adjacent desktop context from the local sidecar store
    Context {
        #[command(subcommand)]
        action: ContextAction,
    },

    /// Import meetings from Granola or a text archive, or process an audio file
    Import {
        /// Source (granola or text), a transcript directory, or an audio file path
        from: String,

        /// Source directory (required for text; Granola defaults to ~/.granola-archivist/output/)
        #[arg(short, long)]
        dir: Option<PathBuf>,

        /// Dry run: show what would be imported without copying
        #[arg(long)]
        dry_run: bool,
    },

    /// Connect your Obsidian/Logseq vault to Minutes
    Vault {
        #[command(subcommand)]
        action: VaultAction,
    },

    /// Enroll, inspect, test, revoke, or delete local voiceprints
    Voice {
        #[command(subcommand)]
        action: voice::VoiceAction,
    },

    /// Enroll your voice for automatic speaker identification
    Enroll {
        /// Enroll from an existing audio file instead of recording
        #[arg(long)]
        file: Option<PathBuf>,
        /// Recording duration in seconds (default: 10)
        #[arg(long, default_value = "10")]
        duration: u64,
    },

    /// List and manage enrolled voice profiles
    Voices {
        /// Delete your voice profile
        #[arg(long)]
        delete: bool,
        /// Output raw JSON
        #[arg(long)]
        json: bool,
    },

    /// Start a live transcript session (real-time meeting transcription)
    Live {
        /// Transcription language (e.g. "en", "ur", "es"). Overrides config.toml setting.
        #[arg(short, long)]
        language: Option<String>,

        /// Audio input device name. Use `minutes devices` to list available devices.
        /// Overrides the [recording] device setting in config.toml.
        #[arg(short = 'D', long)]
        device: Option<String>,

        /// Listen to the microphone only, for a conversation in the room. Without
        /// this, Live records both sides of a call (your microphone and this
        /// computer's audio) whenever a system-audio route is available.
        #[arg(long)]
        mic_only: bool,
    },

    /// Work with the live meeting doc (notes, agenda, agent outline and advice)
    Doc {
        #[command(subcommand)]
        action: Box<doc_cli::DocAction>,
    },

    /// Read or follow the live transcript (delta reads or live streaming)
    Transcript {
        /// Lines since line number N, or duration like "5m", "30s"
        #[arg(long)]
        since: Option<String>,

        /// Show session status only
        #[arg(long)]
        status: bool,

        /// Stream live transcript updates until Ctrl-C (for interactive terminal viewing; agents should use bounded --since reads; defaults to text output)
        #[arg(short, long)]
        follow: bool,

        /// Output format: text or json (defaults to text with --follow, json otherwise)
        #[arg(long, value_parser = ["text", "json"])]
        format: Option<String>,

        /// Include one fresh, clearly provisional current-speech draft
        #[arg(long)]
        include_current: bool,
    },

    /// Open the harness workspace and launch your agent in it (plain terminal, Rex, or herdr)
    Room(Box<RoomCliArgs>),

    /// Cut a WAV clip of a time range from a saved meeting's retained audio or a WAV file
    Clip(Box<ClipCliArgs>),

    /// Open the Meeting Intelligence Dashboard in your browser
    Dashboard {
        /// Port to serve on (default: 3141)
        #[arg(short, long, default_value = "3141")]
        port: u16,

        /// Don't open the browser automatically
        #[arg(long)]
        no_open: bool,
    },

    /// Delete a meeting or voice memo (moves to archive by default, or permanently with --force)
    Delete {
        /// Filename slug or path of the meeting to delete (e.g., "2026-03-17-standup")
        meeting: String,

        /// Also delete the original .wav audio file
        #[arg(long)]
        with_audio: bool,

        /// Permanently delete instead of archiving
        #[arg(long)]
        force: bool,
    },

    /// Confirm or correct speaker attributions for a meeting
    Confirm {
        /// Path to the meeting markdown file
        #[arg(long)]
        meeting: PathBuf,

        /// Non-interactive: specify speaker label to confirm (e.g., SPEAKER_1)
        #[arg(long)]
        speaker: Option<String>,

        /// Non-interactive: name to assign to the speaker
        #[arg(long)]
        name: Option<String>,

        /// Save confirmed speaker's voice profile for future meetings
        #[arg(long)]
        save_voice: bool,
    },
}

#[derive(clap::Args)]
struct RecordArgs {
    /// Optional title for this recording
    #[arg(short, long)]
    title: Option<String>,

    /// Pre-meeting context (what this meeting is about)
    #[arg(short, long)]
    context: Option<String>,

    /// Live capture mode: meeting or quick-thought
    #[arg(long, default_value = "meeting", value_parser = ["meeting", "quick-thought"])]
    mode: String,

    /// Recording intent: auto, memo, room, or call.
    #[arg(long, default_value = "auto", value_parser = ["auto", "memo", "room", "call"])]
    intent: String,

    /// Allow Minutes to continue with a mic-only capture even if a call
    /// is detected and no system-audio route is configured.
    #[arg(long)]
    allow_degraded: bool,

    /// Skip the system-audio readiness probe for this run. Requires a
    /// reason, which is written into recording_health.
    #[arg(long, value_name = "REASON")]
    skip_audio_probe: Option<String>,

    /// Consent basis to stamp into meeting frontmatter.
    /// Values: verbal_all_parties, notice_in_invite, recorded_disclosed, na, unattested.
    #[arg(long, value_name = "BASIS")]
    consent: Option<String>,

    /// Exact disclosure text to stamp into meeting frontmatter.
    #[arg(long, value_name = "TEXT")]
    consent_notice: Option<String>,

    /// Transcription language (e.g. "en", "ur", "es"). Overrides config.toml setting.
    #[arg(short, long)]
    language: Option<String>,

    /// Audio input device name. Use `minutes devices` to list available devices.
    /// Overrides the [recording] device setting in config.toml.
    #[arg(short = 'D', long)]
    device: Option<String>,

    /// Capture source (repeatable). Specify two for multi-source capture.
    /// Example: --source "Yeti Nano" --source "BlackHole 2ch"
    #[arg(long)]
    source: Vec<String>,

    /// Shorthand for --intent call with auto-detected system audio device.
    #[arg(long)]
    call: bool,

    /// Skip live recording — use an existing WAV file as mock recording
    /// output and process it with full diagnostic logging.
    #[arg(long, value_name = "WAV_FILE")]
    diagnose: Option<PathBuf>,

    /// Preserve an interrupted recording — audio, notes, and context —
    /// under a new filename without starting capture.
    #[arg(long, conflicts_with = "diagnose")]
    recover: bool,

    /// Start with the microphone muted. System audio still captures.
    /// Useful for passive attendance (webinars, all-hands). Toggle
    /// mid-recording with `minutes mic-toggle`.
    #[arg(long)]
    mute_mic: bool,

    /// Template slug to apply to summarization (e.g. "standup", "1-on-1").
    /// Use `minutes template list` to see available templates.
    #[arg(long)]
    template: Option<String>,
}

#[derive(clap::Args)]
struct SearchArgs {
    /// Text to search for
    query: String,

    /// Filter by type: meeting or memo
    #[arg(short = 't', long)]
    content_type: Option<String>,

    /// Filter by date (ISO format, e.g., 2026-03-17)
    #[arg(short, long)]
    since: Option<String>,

    /// Maximum number of results
    #[arg(short, long, default_value = "10")]
    limit: usize,

    /// Return structured intent records instead of prose snippets
    #[arg(long)]
    intents_only: bool,

    /// Filter structured intents by kind
    #[arg(long, value_parser = ["action-item", "decision", "open-question", "commitment"])]
    intent_kind: Option<String>,

    /// Filter structured intents by owner / person
    #[arg(long)]
    owner: Option<String>,

    /// Output format: text (human-readable) or json (one JSON object per line)
    #[arg(long, default_value = "text", value_parser = ["text", "json"])]
    format: String,

    /// Force a full re-walk + reindex before searching. Catches edge cases
    /// where mtime alone misses a content change (e.g., editor wrote with
    /// the same mtime). Slower; default Auto is usually enough.
    #[arg(long, conflicts_with = "no_sync")]
    sync: bool,

    /// Avoid a forced rebuild. Minutes still scans stable live sources
    /// into a private, non-persistent search projection for this command.
    #[arg(long, conflicts_with = "sync")]
    no_sync: bool,

    /// Include meetings designated `sensitivity: restricted` (excluded
    /// by default). The override is recorded on the event bus.
    #[arg(long)]
    include_restricted: bool,
}

#[derive(clap::Args)]
struct ProcessArgs {
    /// Path to audio file (.wav, .m4a, .mp3)
    path: PathBuf,

    /// Content type: meeting or memo
    #[arg(short = 't', long, default_value = "memo")]
    content_type: String,

    /// Optional context note (e.g., "idea about onboarding while driving")
    #[arg(short = 'n', long)]
    note: Option<String>,

    /// Optional title
    #[arg(long)]
    title: Option<String>,

    /// Transcription language (e.g. "en", "ur", "es"). Overrides config.toml setting.
    #[arg(short, long)]
    language: Option<String>,

    /// Template slug to apply to summarization (e.g. "standup", "1-on-1").
    /// Use `minutes template list` to see available templates.
    #[arg(long)]
    template: Option<String>,

    /// Inherited descriptor carrying the exact MCP-authorized source revision.
    #[arg(
        long,
        hide = true,
        requires_all = ["authorized_input_bytes", "authorized_input_format"]
    )]
    authorized_input_fd: Option<i32>,

    /// Exact staged-byte length supplied by the trusted MCP bridge.
    #[arg(
        long,
        hide = true,
        requires_all = ["authorized_input_fd", "authorized_input_format"]
    )]
    authorized_input_bytes: Option<u64>,

    /// Original extension used only for descriptor-backed decoder selection.
    #[arg(
        long,
        hide = true,
        requires_all = ["authorized_input_fd", "authorized_input_bytes"]
    )]
    authorized_input_format: Option<String>,
}

#[derive(clap::Args)]
struct AgentAnnotateArgs {
    /// Stable agent identifier from ~/.minutes/agents.allow
    #[arg(long)]
    agent_id: String,

    /// Tool or model names used to produce the annotation
    #[arg(long = "tool")]
    tools: Vec<String>,

    /// Annotation subtype, e.g. coaching, correction, risk, summary
    #[arg(long, default_value = "commentary")]
    subkind: String,

    /// Target meeting identifier, if known
    #[arg(long)]
    meeting_id: Option<String>,

    /// Target meeting markdown path, if known
    #[arg(long)]
    meeting_path: Option<String>,

    /// Start offset of the target span in milliseconds
    #[arg(long)]
    span_start_ms: Option<u64>,

    /// End offset of the target span in milliseconds
    #[arg(long)]
    span_end_ms: Option<u64>,

    /// Annotation body
    #[arg(long)]
    body: String,

    /// Citation or source reference; may be repeated
    #[arg(long = "citation")]
    citations: Vec<String>,

    /// Confidence label
    #[arg(long, default_value = "medium")]
    confidence: String,

    /// JSON object describing provenance
    #[arg(long)]
    provenance: Option<String>,
}

#[derive(Subcommand)]
enum SensitiveAction {
    /// Start a no-capture sensitive meeting
    Start {
        /// Title for the sensitive meeting artifact
        #[arg(short, long)]
        title: Option<String>,
    },
    /// Stop the active sensitive meeting and write its artifact
    Stop,
}

#[derive(Subcommand)]
enum SemanticAction {
    /// Download and verify the embedding model (~310 MB, pinned)
    Setup,
    /// Embed new or changed meetings and drop deleted or restricted ones
    Sync,
    /// Find meetings related to a query by meaning
    Search {
        /// What the meeting was about, in your own words
        query: String,
        /// Maximum number of results
        #[arg(short, long, default_value = "10")]
        limit: usize,
        /// One JSON object per line
        #[arg(long)]
        json: bool,
    },
    /// Show whether the model, worker and index are present
    Status,
    /// Delete the semantic index
    Clear,
}

#[derive(Subcommand)]
enum PeopleAction {
    /// Confirm a canonical name and its variants for future projections.
    Merge {
        /// Canonical (surviving) person: a slug or exact name.
        canonical: String,
        /// Variant people to fold into the canonical: slugs or exact names.
        #[arg(required = true)]
        aliases: Vec<String>,
        /// Save the correction without immediately rebuilding the projection.
        #[arg(long)]
        no_rebuild: bool,
        /// Output raw JSON instead of formatted text
        #[arg(long)]
        json: bool,
    },
}

#[derive(Subcommand)]
enum VocabularyAction {
    /// List local vocabulary entries
    List {
        /// Output raw JSON instead of formatted text
        #[arg(long)]
        json: bool,
    },
    /// Add a local vocabulary entry or alias
    Add {
        /// Entry kind
        #[arg(long, default_value = "term", value_parser = ["person", "organization", "project", "term", "acronym"])]
        kind: String,

        /// Canonical spelling to prefer
        canonical: String,

        /// Spoken variant that should be spelled correctly (e.g. "Taura" for
        /// "Taura Health"). Offered to the transcriber as a spelling to keep.
        /// Repeat for multiple. Do NOT put known misrecognitions here: use
        /// --misspelling, or the transcriber is taught the error (#647).
        #[arg(long = "alias")]
        aliases: Vec<String>,

        /// Known wrong rendering to recognize after the fact (e.g. "patient
        /// tricity"). Used for search and matching, never offered to the
        /// transcriber. On term and acronym entries it is also rewritten to the
        /// canonical spelling in new transcripts (recorded in the meeting's
        /// `spelling_corrections`) and in dictation when its vocabulary cleanup
        /// is on. Repeat for multiple.
        #[arg(long = "misspelling")]
        misspellings: Vec<String>,

        /// Output raw JSON instead of formatted text
        #[arg(long)]
        json: bool,
    },
    /// Remove a vocabulary entry by id
    Remove {
        /// Entry id from `minutes vocabulary list`
        id: String,

        /// Output raw JSON instead of formatted text
        #[arg(long)]
        json: bool,
    },
    /// Suggest vocabulary entries from a meeting file
    Suggest {
        /// Meeting markdown file to inspect
        meeting: PathBuf,

        /// Output raw JSON instead of formatted text
        #[arg(long)]
        json: bool,
    },
    /// Rebuild derived indexes that use vocabulary
    Rebuild {
        /// Output raw JSON instead of formatted text
        #[arg(long)]
        json: bool,
    },
}

#[derive(Subcommand)]
enum VaultAction {
    /// Detect vaults and set up sync
    Setup {
        /// Vault root path (skip auto-detection)
        #[arg(short, long)]
        path: Option<PathBuf>,

        /// Force a specific strategy: symlink, copy, or direct
        #[arg(short, long, value_parser = ["symlink", "copy", "direct"])]
        strategy: Option<String>,

        /// Subdirectory inside the vault for meetings (default: "areas/meetings")
        #[arg(long)]
        subdir: Option<String>,
    },
    /// Check vault sync health
    Status,
    /// Remove vault configuration
    Unlink,
    /// Copy all existing meetings to vault (catch-up for copy strategy)
    Sync,
}

#[derive(Subcommand)]
enum AutoresearchAction {
    /// Compare decode-hint baseline vs candidate runs against a local corpus.
    #[command(name = "decode-hints")]
    Run {
        /// Path to the local corpus manifest JSON
        #[arg(long)]
        corpus: PathBuf,

        /// Output root for local research artifacts (defaults to ~/.minutes/research/decode-hints)
        #[arg(long)]
        out: Option<PathBuf>,

        /// Force a specific engine for every case (for example: whisper, parakeet)
        #[arg(long)]
        engine: Option<String>,

        /// Print the full JSON report envelope to stdout
        #[arg(long)]
        json: bool,
    },

    /// Compare two prior decode-hint eval reports or run directories.
    #[command(name = "compare-decode-hints")]
    Compare {
        /// Left/base report path or run directory
        #[arg(long)]
        left: PathBuf,

        /// Right/candidate report path or run directory
        #[arg(long)]
        right: PathBuf,

        /// Output root for local comparison artifacts (defaults to ~/.minutes/research/decode-hints-comparisons)
        #[arg(long)]
        out: Option<PathBuf>,

        /// Print the full JSON comparison envelope to stdout
        #[arg(long)]
        json: bool,
    },

    /// List recent decode-hint eval and comparison runs.
    #[command(name = "list-decode-hints")]
    List {
        /// Maximum number of recent runs to show
        #[arg(long, default_value_t = 10)]
        limit: usize,

        /// Print the full JSON listing to stdout
        #[arg(long)]
        json: bool,
    },
}

#[derive(Subcommand)]
enum AppleSpeechAction {
    /// Probe Apple speech capability and asset readiness on the current Mac.
    Capabilities {
        /// Print the full JSON capability payload to stdout
        #[arg(long)]
        json: bool,
    },

    /// Run the Apple-vs-current benchmark corpus and write artifacts.
    Benchmark {
        /// Path to the benchmark corpus manifest JSON
        #[arg(long)]
        corpus: PathBuf,

        /// Output root for local research artifacts (defaults to ~/.minutes/research/apple-speech)
        #[arg(long)]
        out: Option<PathBuf>,

        /// Print the full JSON report envelope to stdout
        #[arg(long)]
        json: bool,
    },
}

#[derive(Subcommand)]
enum CopilotAction {
    /// Turn Coach on for the current meeting
    Start {
        /// What you want help with in this meeting
        #[arg(long)]
        goal: String,

        /// How to show suggestions (defaults to the choice in config.toml)
        #[arg(long, value_parser = ["tui", "stdout"])]
        surface: Option<String>,

        /// Per-session coaching policy (defaults to [copilot].mode)
        #[arg(long, value_parser = ["sales", "discovery", "interview", "negotiation", "difficult-conversation", "decision", "generic"])]
        mode: Option<String>,

        /// Own a standalone live capture in this process, enabling ephemeral
        /// partial coaching when the backend and config support it
        #[arg(long)]
        live: bool,
    },
    /// Show what Coach is doing in plain language
    Status {
        /// Print the strict, content-free status contract as JSON
        #[arg(long)]
        json: bool,
    },
    /// Pause suggestions without affecting the recording
    Pause,
    /// Resume suggestions
    Resume,
    /// Stop Coach without affecting the recording
    Stop,
    /// Rate a rendered nudge; adaptation is bounded to the active session
    Feedback {
        /// Nudge ID shown by the TUI or stdout JSON
        #[arg(long)]
        nudge_id: String,

        /// Feedback signal
        #[arg(long, value_parser = ["helpful", "not-helpful", "dismissed"])]
        rating: String,
    },
    /// Replay the versioned coaching corpus and enforce quality baselines
    Eval {
        /// Load versioned JSON fixtures from this directory instead of the built-in corpus
        #[arg(long)]
        fixtures: Option<PathBuf>,

        /// Evaluate the real coaching prompt against this Ollama model
        #[arg(long)]
        model: Option<String>,

        /// Replay fixture order without sleeping to transcript offsets
        #[arg(long)]
        accelerated: bool,

        /// Print the complete machine-readable report instead of the table
        #[arg(long)]
        json: bool,
    },
    /// Set up the private AI Coach needs
    Setup {
        /// Force a specific Ollama model instead of the hardware recommendation
        #[arg(long, conflicts_with = "retune")]
        model: Option<String>,

        /// Re-run hardware selection even when a custom model is configured
        #[arg(long)]
        retune: bool,
    },
}

#[derive(Subcommand)]
enum TemplateCmd {
    /// List installed templates (project + user + bundled)
    List,
    /// Print the contents of a template by slug
    Show {
        /// Template slug (e.g. "standup", "1-on-1")
        slug: String,
    },
    /// Validate a template file (schema check, no execution)
    Validate {
        /// Path to a `.md` template file
        path: PathBuf,
    },
}

#[derive(Subcommand)]
enum ContextAction {
    /// Report observed desktop and screen-context state for the current session
    Status {
        /// Explicit context session id
        #[arg(long)]
        session: Option<String>,

        /// Artifact path already linked to a context session
        #[arg(long)]
        path: Option<PathBuf>,

        /// Output raw JSON
        #[arg(long)]
        json: bool,
    },

    /// Retrieve verified screenshots linked to a context session
    Screen {
        /// Explicit context session id
        #[arg(long)]
        session: Option<String>,

        /// Artifact path already linked to a context session
        #[arg(long)]
        path: Option<PathBuf>,

        /// Select the nearest screenshot around this RFC3339 timestamp
        #[arg(long)]
        at: Option<String>,

        /// Maximum screenshots to return (1-3)
        #[arg(short, long, default_value = "1")]
        limit: usize,

        /// Output raw JSON
        #[arg(long)]
        json: bool,
    },

    /// Summarize desktop context for a session, artifact, or explicit time window
    ActivitySummary {
        /// Explicit context session id
        #[arg(long)]
        session: Option<String>,

        /// Artifact path already linked to a context session
        #[arg(long)]
        path: Option<PathBuf>,

        /// Window start (RFC3339 timestamp)
        #[arg(long)]
        start: Option<String>,

        /// Window end (RFC3339 timestamp)
        #[arg(long)]
        end: Option<String>,

        /// Output raw JSON
        #[arg(long)]
        json: bool,
    },

    /// Search app/window/browser-title context events
    Search {
        /// Text query
        query: String,

        /// Linked meeting path. Required for assistant-policy context reads.
        #[arg(long)]
        path: Option<PathBuf>,

        /// Maximum number of results
        #[arg(short, long, default_value = "20")]
        limit: usize,

        /// Output raw JSON
        #[arg(long)]
        json: bool,
    },

    /// Show the local rewind around a session, linked artifact, or timestamp
    GetMoment {
        /// Explicit context session id
        #[arg(long)]
        session: Option<String>,

        /// Linked artifact path
        #[arg(long)]
        path: Option<PathBuf>,

        /// Explicit timestamp (RFC3339)
        #[arg(long)]
        at: Option<String>,

        /// Minutes before the anchor
        #[arg(long, default_value = "10")]
        before_minutes: i64,

        /// Minutes after the anchor
        #[arg(long, default_value = "10")]
        after_minutes: i64,

        /// Output raw JSON
        #[arg(long)]
        json: bool,
    },
}

fn command_requires_strict_config_bridge(command: &Commands) -> bool {
    matches!(
        command,
        Commands::KnowledgeStatus { .. }
            | Commands::AgentReadiness { .. }
            | Commands::MeetingsRoot { .. }
            | Commands::PolicyAudit
            | Commands::Qmd { .. }
    )
}

fn command_requires_agent_trust_readiness(command: &Commands) -> bool {
    matches!(command, Commands::AgentReadiness { .. })
        || matches!(command, Commands::Copilot { action } if copilot_action_hosts_agent_provider(action))
}

/// Claim the MCP bridge descriptor before any CLI startup work can spawn a
/// subprocess. The descriptor has to be inheritable for the initial exec into
/// `minutes`; leaving it that way during any startup work would disclose raw
/// audio to an unrelated child. Ownership and CLOEXEC are established here,
/// then the exact `File` capability is carried to command dispatch.
fn claim_authorized_process_input(command: &mut Commands) -> Result<Option<std::fs::File>> {
    let fd = match command {
        Commands::Process(args) => args.authorized_input_fd.take(),
        _ => None,
    };
    let Some(fd) = fd else {
        return Ok(None);
    };
    if fd != 3 {
        anyhow::bail!("authorized process input descriptor must be fd 3");
    }

    #[cfg(unix)]
    {
        use std::os::fd::{AsRawFd, FromRawFd};

        let current = unsafe { libc::fcntl(fd, libc::F_GETFD) };
        if current < 0 {
            return Err(std::io::Error::last_os_error().into());
        }
        // SAFETY: the MCP bridge transfers ownership of exactly fd 3. The
        // value was removed from the parsed command, so no later path can take
        // ownership of or close the raw descriptor a second time.
        let file = unsafe { std::fs::File::from_raw_fd(fd) };
        if unsafe { libc::fcntl(file.as_raw_fd(), libc::F_SETFD, current | libc::FD_CLOEXEC) } < 0 {
            return Err(std::io::Error::last_os_error().into());
        }
        Ok(Some(file))
    }

    #[cfg(not(unix))]
    {
        let _ = fd;
        anyhow::bail!("inherited authorized process input is unavailable");
    }
}

#[cfg(unix)]
fn claim_authorized_process_supervisor() -> Result<std::fs::File> {
    use std::io::Read;
    use std::os::fd::{AsRawFd, FromRawFd};
    use std::os::unix::fs::FileTypeExt;

    const SUPERVISOR_FD: i32 = 4;
    let current = unsafe { libc::fcntl(SUPERVISOR_FD, libc::F_GETFD) };
    if current < 0 {
        anyhow::bail!("outer process supervisor capability was unavailable");
    }
    // SAFETY: the process-audio helper transfers ownership of exactly fd 4.
    // The returned File is moved into the lifecycle watcher below, so the raw
    // descriptor cannot be closed or claimed a second time.
    let mut supervisor = unsafe { std::fs::File::from_raw_fd(SUPERVISOR_FD) };
    if unsafe {
        libc::fcntl(
            supervisor.as_raw_fd(),
            libc::F_SETFD,
            current | libc::FD_CLOEXEC,
        )
    } < 0
    {
        anyhow::bail!("outer process supervisor capability was unavailable");
    }
    let file_type = supervisor.metadata()?.file_type();
    if !file_type.is_fifo() && !file_type.is_socket() {
        anyhow::bail!("outer process supervisor capability was invalid");
    }

    // A pipe/socket object is not enough: its peer must still be alive when
    // containment is installed. Probe without blocking, then restore the
    // original status flags before the watcher takes ownership.
    let status_flags = unsafe { libc::fcntl(supervisor.as_raw_fd(), libc::F_GETFL) };
    if status_flags < 0
        || unsafe {
            libc::fcntl(
                supervisor.as_raw_fd(),
                libc::F_SETFL,
                status_flags | libc::O_NONBLOCK,
            )
        } < 0
    {
        anyhow::bail!("outer process supervisor capability was unavailable");
    }
    let mut probe = [0_u8; 1];
    let probe_result = supervisor.read(&mut probe);
    if unsafe { libc::fcntl(supervisor.as_raw_fd(), libc::F_SETFL, status_flags) } < 0 {
        anyhow::bail!("outer process supervisor capability was unavailable");
    }
    match probe_result {
        Err(error) if error.kind() == std::io::ErrorKind::WouldBlock => Ok(supervisor),
        _ => anyhow::bail!("outer process supervisor capability was not live"),
    }
}

#[cfg(unix)]
fn watch_authorized_process_supervisor(mut supervisor: std::fs::File) -> Result<()> {
    use std::io::Read;

    std::thread::Builder::new()
        .name("minutes-process-audio-supervisor".into())
        .spawn(move || {
            let mut byte = [0_u8; 1];
            loop {
                match supervisor.read(&mut byte) {
                    Err(error) if error.kind() == std::io::ErrorKind::Interrupted => continue,
                    // The helper never sends data. EOF or any protocol/error
                    // transition means the outer supervisor was lost, so the
                    // shared group must fail closed instead of being orphaned.
                    _ => unsafe {
                        libc::kill(-libc::getpgrp(), libc::SIGKILL);
                        return;
                    },
                }
            }
        })?;
    Ok(())
}

fn install_authorized_process_containment(has_authorized_input: bool) -> Result<()> {
    const MARKER: &str = "MINUTES_MCP_OUTER_PROCESS_GROUP";
    let marker = std::env::var_os(MARKER);
    std::env::remove_var(MARKER);
    match (has_authorized_input, marker) {
        (false, None) => Ok(()),
        (false, Some(_)) => anyhow::bail!("outer process containment requires authorized input"),
        (true, None) => anyhow::bail!("authorized process input requires outer containment"),
        (true, Some(raw)) => {
            #[cfg(unix)]
            {
                let process_group = raw
                    .to_str()
                    .and_then(|value| value.parse::<i32>().ok())
                    .ok_or_else(|| {
                        anyhow::anyhow!("outer process containment marker was invalid")
                    })?;
                let supervisor = claim_authorized_process_supervisor()?;
                minutes_core::install_validated_outer_process_group(process_group)?;
                watch_authorized_process_supervisor(supervisor)?;
                Ok(())
            }
            #[cfg(not(unix))]
            {
                let _ = raw;
                anyhow::bail!("outer process containment is unavailable")
            }
        }
    }
}

fn main() -> Result<()> {
    if let Some(code) = minutes_core::graph_worker::maybe_run_policy_projection_worker() {
        std::process::exit(code);
    }
    // Must stay ahead of argument parsing: a decode child is re-executed with
    // this binary and must never run a user command line.
    if let Some(code) = minutes_core::audio_decode_worker::maybe_run_audio_decode_worker() {
        std::process::exit(code);
    }
    if let Some(code) = minutes_core::transcribe_worker::maybe_run_transcribe_worker() {
        std::process::exit(code);
    }
    #[cfg(feature = "voice-live")]
    if let Some(result) = local_work_fast_path() {
        return result;
    }
    let mut cli = Cli::parse();
    let verbose = cli.verbose;
    // This must remain the first action after parsing. In particular, do not
    // move logging, config loading, readiness checks, or any subprocess work
    // above the fd claim.
    let mut claimed_authorized_process_input = claim_authorized_process_input(&mut cli.command)?;
    install_authorized_process_containment(claimed_authorized_process_input.is_some())?;

    #[cfg(feature = "voice-live")]
    if let Commands::Talk {
        local_work: true,
        json,
        ..
    } = &cli.command
    {
        return cmd_local_work(*json);
    }

    // Initialize logging.
    //
    // Default filter: app code at INFO (or DEBUG with --verbose), but the
    // whisper.cpp + ggml C-level loggers at WARN. The C loggers are chatty
    // by default — `whisper_vad_detect_speech: detect speech (X.XXs duration)`
    // fires roughly once per 100ms during a recording (issue #163). Demoting
    // them to warn keeps real errors visible without flooding the terminal.
    // RUST_LOG, when set, overrides this default entirely.
    //
    // At a terminal, a person is watching, so routine INFO lines (device
    // selection, sample rates, model paths) are noise and the default is WARN.
    // When stderr is piped or redirected (the desktop app, the MCP server's
    // copilot log, scripts), keep INFO so those logs keep their detail.
    let app_level = default_app_log_level(cli.verbose, std::io::stderr().is_terminal());
    let default_filter = format!("{app_level},whisper_rs=warn,ggml=warn");
    let env_filter = tracing_subscriber::EnvFilter::try_from_default_env()
        .unwrap_or_else(|_| tracing_subscriber::EnvFilter::new(default_filter));
    tracing_subscriber::fmt()
        .with_env_filter(env_filter)
        .with_target(false)
        .with_writer(std::io::stderr)
        .init();

    // Upgrade cleanup is best-effort here so an unsafe legacy cache entry
    // cannot block unrelated recording/export commands. Native graph/search
    // boundaries repeat the retirement check and fail closed before answering.
    if let Err(error) = minutes_core::policy_fs::retire_legacy_policy_caches() {
        tracing::warn!(
            error = %error,
            "legacy policy caches could not be retired at CLI startup"
        );
    }
    // Route whisper.cpp + ggml stderr through the tracing subscriber we just
    // installed. Safe to call multiple times; only the first call has effect.
    // Without this, the C-level logs leak to raw stderr and bypass the filter.
    minutes_core::install_whisper_logging_hooks();

    let strict_bridge = command_requires_strict_config_bridge(&cli.command);
    // QMD registry inspection is an agent-host boundary, not generic CLI
    // startup work. Recording, stop, processing, and other basic commands must
    // never execute QMD merely because the CLI was launched.
    let agent_trust_readiness = command_requires_agent_trust_readiness(&cli.command)
        .then(minutes_core::knowledge::establish_agent_trust_readiness_from_strict_config);
    let mut config = load_cli_config(strict_bridge)?;
    apply_agent_policy_graph_corpus(&cli.command, &mut config)?;
    install_parakeet_panic_hook();

    // Rotate old log files at startup
    minutes_core::logging::rotate_logs().ok();

    let result = match cli.command {
        Commands::RecoverStem {
            path,
            output_dir,
            chunk_secs,
        } => {
            let receipt = minutes_core::stem_recovery::recover_stem(&path, &output_dir, chunk_secs)
                .map_err(anyhow::Error::msg)?;
            println!("{}", serde_json::to_string_pretty(&receipt)?);
            Ok(())
        }
        Commands::Record(args) => {
            let RecordArgs {
                title,
                context,
                mode,
                intent,
                allow_degraded,
                skip_audio_probe,
                consent,
                consent_notice,
                language,
                device,
                source,
                call,
                diagnose,
                recover,
                mute_mic,
                template,
            } = *args;
            if recover {
                match minutes_core::pid::archive_interrupted_recording()? {
                    Some(path) => println!("Saved interrupted recording files with prefix {}. Run minutes record again to start a new recording.", path.display()),
                    None => println!("No interrupted recording files found."),
                }
                return Ok(());
            }
            if let Some(lang) = language {
                config.transcription.language = Some(lang);
            }
            // Validate the template now so the user gets immediate feedback
            // if they typo a slug rather than discovering it after a recording.
            if let Some(slug) = template.as_deref() {
                minutes_core::TemplateResolver::new()
                    .resolve(slug)
                    .map_err(|e| anyhow::anyhow!("{}", e))?;
            }

            resolve_recording_device_overrides(&mut config, &source, device, call)?;

            // Pre-arm the mute sentinel so the recording starts with the mic
            // muted. The record loop picks this up on its first iteration.
            if mute_mic {
                minutes_core::streaming::set_mic_muted_with_sentinel(true);
                eprintln!("[minutes] Starting with microphone muted (system audio only).");
            }

            if call && source.len() < 2 && call_uses_core_audio_tap(&config) {
                eprintln!(
                    "[minutes] Capturing this computer's audio with the Core Audio process tap (recording.capture_backend)."
                );
            } else if call && source.len() < 2 {
                // --call with auto-detect: resolve loopback device
                if call_uses_wasapi_loopback(&config) {
                    eprintln!(
                        "[minutes] Capturing what Windows plays, on its default output device. No extra driver is needed."
                    );
                } else if let Some(loopback) = minutes_core::capture::detect_loopback_device() {
                    eprintln!(
                        "[minutes] Detected system audio device: {}\n\
                         Starting CLI dual-source call capture.\n\
                         {}\n\
                         If you intended a mic-only fallback instead, omit `--call` and choose one explicit input device.",
                        loopback,
                        desktop_call_capture_workaround()
                    );
                } else {
                    let advice = if cfg!(target_os = "windows") {
                        "To capture call audio, connect speakers or headphones. No extra driver is needed."
                    } else {
                        "To capture call audio, install a loopback driver:\n\
                         macOS: brew install blackhole-2ch"
                    };
                    eprintln!(
                        "[minutes] No system audio device detected.\n\
                         {advice}\n\
                         {}\n\
                         Without a loopback route, the CLI can only record a single input device.",
                        desktop_call_capture_workaround()
                    );
                }
            }

            if let Some(wav_path) = diagnose {
                cmd_diagnose(&wav_path, title.as_deref(), &config)
            } else {
                let effective_intent = if call && intent == "auto" {
                    "call"
                } else {
                    &intent
                };
                cmd_record(
                    title,
                    context,
                    &mode,
                    effective_intent,
                    allow_degraded,
                    skip_audio_probe.as_deref(),
                    consent.as_deref(),
                    consent_notice.as_deref(),
                    template,
                    &config,
                )
            }
        }
        Commands::Note { text, meeting } => cmd_note(&text, meeting.as_deref(), &config),
        #[cfg(feature = "voice-live")]
        Commands::Talk {
            local_work,
            ptt,
            open_mic,
            device,
            mute,
            json,
        } => {
            if local_work {
                cmd_local_work(json)
            } else {
                cmd_talk(&config, ptt, open_mic, device, mute, json)
            }
        }
        Commands::Stop { dictation: true } => cmd_stop_dictation(),
        Commands::Stop { dictation: false } => cmd_stop(&config),
        Commands::Sensitive { action } => cmd_sensitive(action, &config),
        Commands::Extend => {
            if !minutes_core::pid::status().recording {
                eprintln!("No active recording to extend.");
                std::process::exit(1);
            }
            minutes_core::capture::write_extend_sentinel()?;
            eprintln!("Recording extended — auto-stop timers reset.");
            Ok(())
        }
        Commands::MicToggle { state } => cmd_mic_toggle(state.as_deref()),
        Commands::ToggleRecording { mode } => cmd_toggle_recording(&mode, &config),
        Commands::ToggleDictation => cmd_toggle_dictation(),
        Commands::ProcessQueue => cmd_process_queue(&config),
        Commands::PolicyAudit => cmd_policy_audit(),
        Commands::ParakeetHelper {
            binary,
            model_path,
            audio_path,
            vocab_path,
            model_id,
            gpu,
            fp16,
            vad_path,
            vad_threshold,
        } => cmd_parakeet_helper(
            &binary,
            &model_path,
            &audio_path,
            &vocab_path,
            &model_id,
            gpu,
            fp16,
            vad_path.as_deref(),
            vad_threshold,
            &config,
        ),
        Commands::ParakeetBenchmark {
            binary,
            model_path,
            audio_path,
            vocab_path,
            model_id,
            gpu,
            vad_path,
            vad_threshold,
        } => cmd_parakeet_benchmark(
            &binary,
            &model_path,
            &audio_path,
            &vocab_path,
            &model_id,
            gpu,
            vad_path.as_deref(),
            vad_threshold,
            &config,
        ),
        Commands::PreflightRecord {
            mode,
            intent,
            allow_degraded,
            json,
        } => cmd_preflight_record(&mode, &intent, allow_degraded, json, &config),
        Commands::KnowledgeStatus { json } => cmd_knowledge_status(json),
        Commands::AgentReadiness { json } => cmd_agent_readiness(
            json,
            agent_trust_readiness
                .as_ref()
                .expect("agent readiness command establishes its boundary"),
        ),
        Commands::MeetingsRoot { json } => cmd_meetings_root(json),
        Commands::Status => cmd_status(),
        Commands::Jobs { all, json, limit } => cmd_jobs(all, json, limit),
        Commands::Paths { json } => cmd_paths(json, &config),
        Commands::Storage { json } => cmd_storage(json, &config),
        Commands::Cleanup {
            apply,
            older_than,
            json,
        } => cmd_cleanup(apply, older_than.as_deref(), json, &config),
        Commands::Autoresearch { action } => match action {
            AutoresearchAction::Run {
                corpus,
                out,
                engine,
                json,
            } => cmd_autoresearch_decode_hints(&corpus, out.as_deref(), engine.as_deref(), json),
            AutoresearchAction::Compare {
                left,
                right,
                out,
                json,
            } => cmd_autoresearch_compare_decode_hints(&left, &right, out.as_deref(), json),
            AutoresearchAction::List { limit, json } => {
                cmd_autoresearch_list_decode_hints(limit, json)
            }
        },
        Commands::AppleSpeech { action } => match action {
            AppleSpeechAction::Capabilities { json } => cmd_apple_speech_capabilities(json),
            AppleSpeechAction::Benchmark { corpus, out, json } => {
                cmd_apple_speech_benchmark(&corpus, out.as_deref(), json, &config)
            }
        },
        Commands::Semantic { action } => cmd_semantic(action, &config),
        Commands::Capabilities { json } => cmd_capabilities(json),
        Commands::Search(args) => {
            let SearchArgs {
                query,
                content_type,
                since,
                limit,
                intents_only,
                intent_kind,
                owner,
                format,
                sync,
                no_sync,
                include_restricted,
            } = *args;
            cmd_search(
                &query,
                content_type,
                since,
                limit,
                intents_only,
                intent_kind,
                owner,
                &format,
                resolve_sync_mode(sync, no_sync),
                include_restricted,
                &config,
            )
        }
        Commands::Actions {
            assignee,
            include_restricted,
        } => cmd_actions(assignee.as_deref(), include_restricted, &config),
        Commands::Consistency {
            dir,
            owner,
            stale_after_days,
            wiki,
            fail_on_error,
        } => {
            if let Some(dir) = dir {
                config.output_dir = dir;
            }
            cmd_consistency(
                owner.as_deref(),
                stale_after_days,
                wiki.as_deref(),
                fail_on_error,
                &config,
            )
        }
        Commands::Person { name } => cmd_person(&name, &config),
        Commands::People {
            action,
            rebuild,
            json,
            limit,
        } => match action {
            Some(PeopleAction::Merge {
                canonical,
                aliases,
                no_rebuild,
                json: merge_json,
            }) => cmd_people_merge(
                &canonical,
                &aliases,
                no_rebuild,
                // Accept `--json` whether typed on `people` or on `merge`, so the
                // otherwise-inert parent flag isn't silently ignored.
                json || merge_json,
                &config,
            ),
            None => cmd_people(rebuild, json, limit, &config),
        },
        Commands::Vocabulary { action } => cmd_vocabulary(action, &config),
        Commands::Commitments {
            person,
            json,
            limit,
        } => cmd_commitments(person.as_deref(), json, limit, &config),
        Commands::Research {
            query,
            content_type,
            since,
            attendee,
            include_restricted,
        } => cmd_research(
            &query,
            content_type,
            since,
            attendee,
            include_restricted,
            &config,
        ),
        Commands::List {
            limit,
            content_type,
            sync,
            no_sync,
            include_restricted,
        } => cmd_list(
            limit,
            content_type,
            resolve_sync_mode(sync, no_sync),
            include_restricted,
            &config,
        ),
        Commands::Export {
            content_type,
            output,
        } => cmd_export(content_type, output, &config),
        Commands::Ingest { path, all, dry_run } => cmd_ingest(path, all, dry_run, &config),
        Commands::Clean { meeting, apply } => cmd_clean(&meeting, apply, &config),
        Commands::RedoSpeakerMapping {
            meeting,
            apply,
            engine,
            json,
        } => cmd_redo_speaker_mapping(&meeting, apply, engine, json, &config),
        Commands::Resummarize {
            meeting,
            wait_for_reset,
            apply,
            engine,
            template,
            ingest,
            json,
        } => cmd_resummarize(
            &meeting,
            engine,
            minutes_core::resummarize::ResummarizeOptions {
                apply,
                wait_for_reset,
                template_override: template,
                refresh: minutes_core::derived::RefreshOptions {
                    ingest_knowledge: ingest,
                },
            },
            json,
            &config,
        ),
        Commands::Process(args) => {
            let ProcessArgs {
                path,
                content_type,
                note,
                title,
                language,
                template,
                authorized_input_fd,
                authorized_input_bytes,
                authorized_input_format,
            } = *args;
            debug_assert!(authorized_input_fd.is_none());
            if let Some(lang) = language {
                config.transcription.language = Some(lang);
            }
            let trace_content_type = match content_type.as_str() {
                "meeting" => ContentType::Meeting,
                "memo" => ContentType::Memo,
                other => anyhow::bail!("unknown content type: {}. Use 'meeting' or 'memo'.", other),
            };
            let authorized_input = match (
                claimed_authorized_process_input.take(),
                authorized_input_bytes,
                authorized_input_format.as_deref(),
            ) {
                (Some(file), Some(byte_length), Some(format)) => {
                    #[cfg(unix)]
                    {
                        Some(
                            minutes_core::pipeline::AuthorizedProcessAudioInput::from_claimed_inherited_file(
                                file,
                                byte_length,
                                format,
                            )?,
                        )
                    }
                    #[cfg(not(unix))]
                    {
                        let _ = (file, byte_length, format);
                        anyhow::bail!("inherited authorized process input is unavailable");
                    }
                }
                (None, None, None) => None,
                _ => anyhow::bail!("incomplete authorized process input proof"),
            };
            let _trace_guard = minutes_core::process_trace::start_process_trace(
                &path,
                trace_content_type,
                &config,
            );
            let mut entered_pipeline = false;
            let result = (|| -> Result<()> {
                // Save note as context for the pipeline
                if let Some(ref n) = note {
                    minutes_core::notes::save_context(n)?;
                }
                let resolved_template = match template.as_deref() {
                    Some(slug) => Some(
                        minutes_core::TemplateResolver::new()
                            .resolve(slug)
                            .map_err(|e| anyhow::anyhow!("{}", e))?,
                    ),
                    None => None,
                };
                entered_pipeline = true;
                let result = cmd_process(
                    &path,
                    &content_type,
                    title.as_deref(),
                    resolved_template.as_ref(),
                    authorized_input.as_ref(),
                    &config,
                );
                if note.is_some() {
                    minutes_core::notes::cleanup();
                }
                result
            })();
            if !entered_pipeline {
                if let Err(error) = &result {
                    minutes_core::process_trace::stage_with_extra(
                        "process.error",
                        serde_json::json!({"error": error.to_string()}),
                    );
                }
            }
            result
        }
        Commands::Transcribe {
            path,
            json,
            language,
            diarize: do_diarize,
            doubt: do_doubt,
        } => {
            if let Some(lang) = language {
                config.transcription.language = Some(lang);
            }
            cmd_transcribe(&path, json, do_diarize, do_doubt, &config)
        }
        Commands::Template { cmd } => cmd_template(cmd),
        Commands::Watch { dir, language } => {
            if let Some(lang) = language {
                config.transcription.language = Some(lang);
            }
            cmd_watch(dir.as_deref(), &config)
        }
        Commands::Dictate {
            stdout,
            note_only,
            language,
            device,
            preflight,
        } => {
            if let Some(lang) = language {
                config.transcription.language = Some(lang);
            }
            if let Some(dev) = device {
                config.recording.device = Some(dev);
            }
            if preflight {
                cmd_dictate_preflight(&config)
            } else {
                cmd_dictate(stdout, note_only, &config)
            }
        }
        Commands::Devices => cmd_devices(),
        Commands::Sources => cmd_sources(),
        Commands::Setup {
            model,
            download_only,
            vad,
            list,
            diarization,
            enhance,
            parakeet,
            parakeet_model,
            sherpa,
            sherpa_model,
            transcribe,
            transcribe_dictation,
            tinyasr,
            tinyasr_pack,
            demo,
        } => {
            if vad {
                cmd_setup_vad()
            } else if demo {
                cmd_setup_demo()
            } else if parakeet {
                cmd_setup_parakeet(&parakeet_model)
            } else if transcribe {
                cmd_setup_transcribe(&config)
            } else if transcribe_dictation {
                cmd_setup_transcribe_dictation(&config)
            } else if tinyasr {
                cmd_setup_tinyasr(&config, tinyasr_pack.as_deref())
            } else if sherpa_model.is_some() {
                cmd_setup_orukeet(&config)
            } else if sherpa {
                cmd_setup_sherpa(&config, true)
            } else if list {
                cmd_setup("small", true, false, false)
            } else if diarization {
                cmd_setup(model.as_deref().unwrap_or("small"), false, true, false)
            } else if enhance {
                cmd_setup_enhance(model.as_deref().unwrap_or("deepfilternet3"))
            } else {
                let plan = setup_plan(model.as_deref(), &config);
                eprintln!("Setup selection: {}", plan.reason);
                // Choosing the speech model is the user's decision. A CLI run
                // by an assistant surface (every Minutes MCP server marks its
                // child processes with MINUTES_CLI_RESTRICTED_POLICY=deny) only
                // downloads. Old Claude Desktop extensions misread the current
                // `health --json` and ran `setup --model tiny` on every launch,
                // silently resetting the user's model to tiny.
                let assistant_surface = !assistant_policy_allows_restricted_content();
                let select_model =
                    setup_selects_model(model.is_some(), download_only, assistant_surface);
                if model.is_some() && !download_only && assistant_surface {
                    eprintln!(
                        "Run by an assistant, so this only downloads the model. Your saved model selection is unchanged."
                    );
                }
                if select_model {
                    eprintln!(
                        "This will set transcription.model = \"{}\". Use --download-only to install it without changing your selection.",
                        plan.whisper_model
                    );
                } else {
                    eprintln!("Saved model and engine selections will be preserved.");
                }
                if model.is_none() && !is_downloadable_whisper_model(&plan.whisper_model) {
                    eprintln!(
                        "Keeping custom Whisper model {}; manage its file separately.",
                        plan.whisper_model
                    );
                } else {
                    cmd_setup(&plan.whisper_model, false, false, select_model)?;
                }
                if model.is_none() {
                    // Live and dictation have independent selections. Installing
                    // their models must never replace the batch model.
                    let mut installed = vec![plan.whisper_model.as_str()];
                    for live_model in [&config.dictation.model, &config.live_transcript.model] {
                        if !live_model.is_empty() && !installed.contains(&live_model.as_str()) {
                            if is_downloadable_whisper_model(live_model) {
                                cmd_setup(live_model, false, false, false)?;
                                installed.push(live_model);
                            } else {
                                eprintln!("Keeping custom live/dictation model {live_model}; manage its file separately.");
                            }
                        }
                    }
                }
                if plan.install_sherpa {
                    cmd_setup_sherpa(&config, false)?;
                }
                Ok(())
            }
        }
        Commands::Qmd { action, collection } => cmd_qmd(&action, &collection),
        Commands::Automate {
            kind,
            output,
            delivery_target,
            json,
        } => cmd_automate(&kind, output, delivery_target.as_deref(), json, &config),
        Commands::Service { action } => {
            #[cfg(target_os = "macos")]
            {
                cmd_service(&action)
            }
            #[cfg(target_os = "linux")]
            {
                cmd_service_linux(&action)
            }
            #[cfg(not(any(target_os = "macos", target_os = "linux")))]
            {
                let _ = action;
                eprintln!("On Windows, use Task Scheduler to schedule:");
                eprintln!("  minutes watch                              (always running)");
                eprintln!("  minutes automate weekly-summary --json     (weekly)");
                eprintln!("  minutes automate proactive-context --json  (daily)");
                Ok(())
            }
        }
        Commands::Logs { errors, lines } => cmd_logs(errors, lines),
        Commands::Health { json } => cmd_health(json),
        Commands::Demo { full, clean, query } => {
            if clean {
                let removed = demo_data::clean_demo_meetings(&config.output_dir)?;
                if removed > 0 {
                    eprintln!("\nRemoved {} demo meeting(s).", removed);
                    if full {
                        eprintln!();
                        cmd_demo_full(&config)?;
                    }
                } else {
                    eprintln!("No demo meetings found to remove.");
                    if full {
                        cmd_demo_full(&config)?;
                    }
                }
                Ok(())
            } else if query {
                demo_data::query_demo(&config.output_dir)
            } else if full {
                cmd_demo_full(&config)
            } else {
                cmd_demo(&config)
            }
        }
        Commands::Schema => cmd_schema(),
        Commands::Get {
            slug,
            json,
            compact_json,
            include_restricted,
        } => cmd_get(&slug, json, compact_json, include_restricted, &config),
        Commands::Events {
            limit,
            event_type,
            since,
            follow,
            since_seq,
        } => cmd_events(limit, event_type, since, follow, since_seq, &config),
        Commands::Copilot { action } => {
            cmd_copilot(action, &mut config, agent_trust_readiness.as_ref())
        }
        Commands::AgentAnnotate(args) => {
            let AgentAnnotateArgs {
                agent_id,
                tools,
                subkind,
                meeting_id,
                meeting_path,
                span_start_ms,
                span_end_ms,
                body,
                citations,
                confidence,
                provenance,
            } = *args;
            cmd_agent_annotate(
                agent_id,
                tools,
                subkind,
                meeting_id,
                meeting_path,
                span_start_ms,
                span_end_ms,
                body,
                citations,
                confidence,
                provenance,
            )
        }
        Commands::Insights {
            kind,
            confidence,
            participant,
            since,
            limit,
            actionable,
        } => cmd_insights(kind, confidence, participant, since, limit, actionable),
        Commands::Context { action } => cmd_context(action, &config),
        Commands::Import { from, dir, dry_run } => {
            cmd_import(&from, dir.as_deref(), dry_run, verbose, &config)
        }
        Commands::Vault { action } => match action {
            VaultAction::Setup {
                path,
                strategy,
                subdir,
            } => cmd_vault_setup(path, strategy, subdir, config),
            VaultAction::Status => cmd_vault_status(&config),
            VaultAction::Unlink => cmd_vault_unlink(config),
            VaultAction::Sync => cmd_vault_sync(&config),
        },
        Commands::Voice { action } => voice::run(action, &config),
        Commands::Enroll { file, duration } => cmd_enroll(file.as_deref(), duration, &config),
        Commands::Voices { delete, json } => cmd_voices(delete, json),
        Commands::Delete {
            meeting,
            with_audio,
            force,
        } => cmd_delete(&meeting, with_audio, force, &config),
        Commands::Confirm {
            meeting,
            speaker,
            name,
            save_voice,
        } => cmd_confirm(
            &meeting,
            speaker.as_deref(),
            name.as_deref(),
            save_voice,
            &config,
        ),
        Commands::Live {
            language,
            device,
            mic_only,
        } => {
            if let Some(lang) = language {
                config.transcription.language = Some(lang);
            }
            // Standalone Live hears one input device. On a call through
            // headphones that misses the other side entirely, so, like the
            // desktop app's Go Live (#1110), record both sides with the live
            // transcript on whenever a system-audio route is available.
            // Only for a person at a terminal: the MCP server and
            // `toggle-recording --mode live` spawn Live without one and track
            // the live transcript's own PID file, which a recording never
            // writes, so they keep the single-device session.
            let interactive = std::io::stdin().is_terminal() && std::io::stderr().is_terminal();
            if !mic_only && interactive {
                match live_both_sides_config(&config, device.as_deref()) {
                    Ok(call_config) => {
                        eprintln!(
                            "[minutes] Live is capturing both sides: your microphone and this computer's audio, with the live transcript on. For a conversation in the room, use `minutes live --mic-only`."
                        );
                        return cmd_record(
                            None,
                            None,
                            "meeting",
                            "call",
                            false,
                            None,
                            None,
                            None,
                            None,
                            &call_config,
                        );
                    }
                    Err(reason) => {
                        eprintln!(
                            "[minutes] Live is listening to your microphone only, so on a call through headphones the other side will not be transcribed. {reason}\n  To capture both sides, add a system-audio route (`minutes sources` lists devices) or use `minutes record --call`. For a conversation in the room, `minutes live --mic-only` skips this check."
                        );
                    }
                }
            }
            if let Some(dev) = device {
                config.recording.device = Some(dev);
            }
            cmd_live(&config)
        }
        Commands::Doc { action } => doc_cli::cmd_doc(*action, &config),
        Commands::Transcript {
            since,
            status,
            follow,
            format,
            include_current,
        } => cmd_transcript(
            since.as_deref(),
            status,
            follow,
            format.as_deref(),
            include_current,
        ),
        Commands::Room(mut args) => match args.action.take() {
            Some(RoomCliAction::Corrections { action }) => {
                room::cmd_room_corrections(action, &config)
            }
            Some(RoomCliAction::List { ttl_hours, json }) => {
                room::cmd_room_list(ttl_hours, json || args.json, &config)
            }
            Some(RoomCliAction::Prune {
                ttl_hours,
                dry_run,
                json,
            }) => room::cmd_room_prune(
                ttl_hours,
                dry_run || args.dry_run,
                json || args.json,
                &config,
            ),
            None => room::cmd_room(
                room::RoomArgs {
                    host: room::HostSelection::parse(&args.host)?,
                    mode: minutes_core::scoped_room::RoomMode::parse(&args.mode)
                        .map_err(|e| anyhow::anyhow!(e))?,
                    scoped: args.scoped,
                    allow_network: args.allow_network,
                    allow_read: args.allow_read,
                    allow_env: args.allow_env,
                    scope_person: args.scope_person,
                    scope_meeting: args.scope_meeting,
                    max_meetings: args.max_meetings,
                    print_profile: args.print_profile,
                    keep_room: args.keep_room,
                    rex_session: args.rex_session,
                    label: args.label,
                    agent: args.agent,
                    no_agent: args.no_agent,
                    with_doc: args.doc,
                    doc_session: args.doc_session,
                    prep: args.prep,
                    prep_topic: args.prep_topic,
                    prep_person: args.prep_person,
                    cwd: args.cwd,
                    print_resume_rule: args.print_resume_rule,
                    print_path: args.print_path,
                    dry_run: args.dry_run,
                    json: args.json,
                },
                &config,
            ),
        },
        Commands::Clip(args) => {
            if let Some(dir) = args.dir.clone() {
                config.output_dir = dir;
            }
            cmd_clip(*args, &config)
        }
        Commands::Dashboard { port, no_open } => dashboard::serve(&config, port, !no_open),
    };

    minutes_core::parakeet_sidecar::shutdown_global_parakeet_sidecar();
    result
}

#[cfg(feature = "voice-live")]
fn local_work_fast_path() -> Option<Result<()>> {
    let args: Vec<std::ffi::OsString> = std::env::args_os().skip(1).collect();
    let is_local_work = args.iter().any(|arg| arg.to_str() == Some("talk"))
        && args.iter().any(|arg| arg.to_str() == Some("--local-work"));
    if !is_local_work {
        return None;
    }
    if std::env::var_os("MINUTES_MCP_OUTER_PROCESS_GROUP").is_some() {
        return Some(Err(anyhow::anyhow!(
            "local work mode cannot run inside authorized process containment"
        )));
    }
    Some(cmd_local_work(
        args.iter().any(|arg| arg.to_str() == Some("--json")),
    ))
}

/// Offline counterpart using the exact same checkpoint store as Voice Live.
#[cfg(feature = "voice-live")]
fn cmd_local_work(json: bool) -> Result<()> {
    let mut work = minutes_core::voice_live::LocalWork::new();
    eprintln!("Offline work mode. /work new GOAL, /work debrief WORDS, /work park, /work list, /work resume ID, /work show; q exits. Nothing is shared.");
    let stdin = std::io::stdin();
    let mut input = stdin.lock();
    loop {
        let mut line = String::new();
        let count = std::io::Read::by_ref(&mut input)
            .take(16_385)
            .read_line(&mut line)?;
        if count == 0 {
            break;
        }
        if count > 16_384 {
            anyhow::bail!("local command exceeds 16384 bytes");
        }
        let line = line.trim();
        if matches!(line, "q" | "quit" | "exit") {
            break;
        }
        if line.is_empty() {
            continue;
        }
        let result = work.command(line);
        if json {
            println!(
                "{}",
                match result {
                    Ok(text) => serde_json::json!({"type":"local", "text":text}),
                    Err(error) => serde_json::json!({"type":"local_error", "error":error}),
                }
            );
        } else {
            match result {
                Ok(text) => println!("{text}"),
                Err(error) => eprintln!("{error}"),
            }
        }
    }
    Ok(())
}

/// `minutes talk`: run one Voice Live session in the terminal.
/// (`minutes voice` is speaker enrollment, so the assistant uses a different verb.)
///
/// Stdin drives the session: an empty line toggles push-to-talk (in `--ptt` mode),
/// any other line is sent to the model as typed text, and `q` ends the session.
/// Ctrl-C ends it too. Events print to stdout; instructions print to stderr.
#[cfg(feature = "voice-live")]
fn cmd_talk(
    config: &Config,
    ptt: bool,
    open_mic: bool,
    device: Option<String>,
    mute: bool,
    json: bool,
) -> Result<()> {
    use minutes_core::voice_live::{
        self, SessionOptions, TalkMode, VoiceLiveEvent, VoiceLiveState,
    };
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::sync::{mpsc, Arc, Mutex};

    voice_live::preflight(config).map_err(|e| anyhow::anyhow!("{e}"))?;

    let mode = if ptt {
        TalkMode::PushToTalk
    } else if open_mic {
        TalkMode::OpenMic
    } else {
        voice_live::default_talk_mode(config)
    };
    if mode == TalkMode::OpenMic && !voice_live::echo_cancellation_available(config) {
        eprintln!(
            "Open mic without echo cancellation. Use headphones, or the assistant hears itself through the speakers and interrupts mid-sentence. `--ptt` avoids this."
        );
    }
    let closed = Arc::new(AtomicBool::new(false));
    let closed_in_events = Arc::clone(&closed);
    let render_state = Arc::new(Mutex::new(VoiceEventRenderState::default()));
    let render_state_in_events = Arc::clone(&render_state);
    // Shared with the event callback so the meter only draws while a press is
    // in progress. Without any visible sign of input, a session waiting for the
    // user is indistinguishable from a microphone that is not working, which
    // has already cost one debugging session.
    let holding = Arc::new(AtomicBool::new(false));
    let holding_in_events = Arc::clone(&holding);
    let session = voice_live::start(
        config,
        SessionOptions {
            mode,
            device,
            mute_playback: mute,
            // The terminal has a key to hold, so if echo cancellation turns out
            // to be unavailable the session may fall back to plain capture and
            // say so, rather than refusing the way the tray does.
            require_open_mic: false,
        },
        move |event| {
            // Level arrives many times a second. It is the only evidence the
            // microphone is live, so draw it while the user is holding the key
            // and stay silent otherwise.
            if let VoiceLiveEvent::Level { rms } = event {
                if !json && holding_in_events.load(Ordering::SeqCst) {
                    eprint!("\r  {}", input_meter(rms));
                    let _ = std::io::stderr().flush();
                }
                return;
            }
            if matches!(
                event,
                VoiceLiveEvent::PlaybackLevel { .. } | VoiceLiveEvent::OutputDevice { .. }
            ) {
                return;
            }
            if json {
                if let Ok(line) = serde_json::to_string(&event) {
                    println!("{line}");
                }
            } else {
                let mut render_state = render_state_in_events
                    .lock()
                    .unwrap_or_else(|poisoned| poisoned.into_inner());
                print_voice_event(&event, &mut render_state);
            }
            if matches!(event, VoiceLiveEvent::Closed { .. }) {
                closed_in_events.store(true, Ordering::SeqCst);
            }
        },
    )
    .map_err(|e| anyhow::anyhow!("{e}"))?;

    eprintln!("Local work commands: /help, /work new GOAL, /work park, /work resume ID, /work share. /cancel stops queued calls. Requests that need review display their approval command here.");
    if let Some(path) = &session.log_path {
        eprintln!("Session log: {}", path.display());
    }
    match mode {
        TalkMode::PushToTalk => {
            eprintln!("Push-to-talk. Enter: start talking, Enter again: stop. Type text to send it. q: quit.")
        }
        TalkMode::OpenMic => {
            eprintln!("Open mic. Just talk; speaking over the assistant interrupts it. Type text to send it. q: quit.")
        }
    }

    let interrupted = Arc::new(AtomicBool::new(false));
    let interrupted_in_handler = Arc::clone(&interrupted);
    ctrlc::set_handler(move || {
        if interrupted_in_handler.swap(true, Ordering::SeqCst) {
            // Same rule as the other interrupt paths: leave C++ static
            // teardown unrun (#998). Talk transcribes remotely today, so no
            // whisper context is live here, but a force-quit is the wrong
            // place to depend on that staying true.
            minutes_core::exit_without_cxx_teardown(130);
        }
    })?;

    // Stdin on its own thread so Ctrl-C and a remote close are noticed promptly.
    let (lines_tx, lines_rx) = mpsc::channel::<String>();
    std::thread::spawn(move || {
        let stdin = std::io::stdin();
        for line in stdin.lock().lines() {
            match line {
                Ok(l) => {
                    if lines_tx.send(l).is_err() {
                        break;
                    }
                }
                Err(_) => break,
            }
        }
    });

    let mut talking = false;
    loop {
        if interrupted.load(Ordering::SeqCst) || closed.load(Ordering::SeqCst) {
            break;
        }
        if !session.is_running() {
            break;
        }
        match lines_rx.recv_timeout(Duration::from_millis(200)) {
            Ok(line) => {
                let text = line.trim();
                if text.eq_ignore_ascii_case("q")
                    || text.eq_ignore_ascii_case("quit")
                    || text.eq_ignore_ascii_case("exit")
                {
                    break;
                }
                if text.is_empty() {
                    if mode == TalkMode::PushToTalk {
                        if talking {
                            session.ptt_end();
                            talking = false;
                            holding.store(false, Ordering::SeqCst);
                            if !json {
                                // Wipe the meter before writing under it.
                                eprintln!("\r{:width$}\r(sent)", "", width = METER_LINE_WIDTH);
                            }
                        } else {
                            session.ptt_start();
                            talking = true;
                            holding.store(true, Ordering::SeqCst);
                            if !json {
                                eprintln!("(listening, Enter to send)");
                            }
                        }
                    }
                    continue;
                }
                session.send_text(text);
            }
            Err(mpsc::RecvTimeoutError::Timeout) => {}
            Err(mpsc::RecvTimeoutError::Disconnected) => break,
        }
    }
    let _ = VoiceLiveState::Closed;
    session.stop();
    if !json {
        eprintln!("Voice session ended.");
    }
    Ok(())
}

/// Width to clear when wiping the meter line.
#[cfg(feature = "voice-live")]
const METER_LINE_WIDTH: usize = 32;

/// A small live input meter, so a held key visibly differs from a dead mic.
///
/// Speech sits far below full scale, so the bar is scaled for the quiet end
/// rather than linearly: at a linear scale ordinary talking barely moves it and
/// the meter answers the wrong question.
#[cfg(feature = "voice-live")]
fn input_meter(rms: f32) -> String {
    const BARS: usize = 20;
    let level = (rms.max(0.0).sqrt() * 2.2).min(1.0);
    let filled = ((level * BARS as f32).round() as usize).min(BARS);
    let mut out = String::with_capacity(BARS + 12);
    out.push('[');
    for i in 0..BARS {
        out.push(if i < filled { '=' } else { ' ' });
    }
    out.push(']');
    if filled == 0 {
        out.push_str(" quiet");
    }
    out
}

/// Human-readable rendering of one Voice Live event for `minutes talk`.
#[cfg(feature = "voice-live")]
#[derive(Default)]
struct VoiceEventRenderState {
    last_state: Option<minutes_core::voice_live::VoiceLiveState>,
    printed_ready: bool,
}

#[cfg(feature = "voice-live")]
fn print_voice_event(
    event: &minutes_core::voice_live::VoiceLiveEvent,
    render_state: &mut VoiceEventRenderState,
) {
    use minutes_core::voice_live::{VoiceLiveEvent, VoiceLiveState};
    match event {
        VoiceLiveEvent::State { state } => {
            if render_state.last_state == Some(*state) {
                return;
            }
            render_state.last_state = Some(*state);
            let label = match state {
                VoiceLiveState::Connecting => "connecting",
                VoiceLiveState::Ready if !render_state.printed_ready => {
                    render_state.printed_ready = true;
                    "ready"
                }
                VoiceLiveState::Ready | VoiceLiveState::Listening => return,
                VoiceLiveState::Thinking => "thinking",
                VoiceLiveState::Speaking => "speaking",
                VoiceLiveState::Closed => "closed",
            };
            println!("[{label}]");
        }
        VoiceLiveEvent::Status { text } => println!("  {text}"),
        VoiceLiveEvent::Local { text } => println!("[local] {text}"),
        VoiceLiveEvent::Review { proposal } => {
            // JSON escaping prevents terminal control sequences in untrusted
            // document/email bodies from controlling the terminal.
            println!(
                "[review] {}\nType /approve {} to execute these exact details, or /reject.",
                serde_json::to_string_pretty(proposal).unwrap_or_default(),
                proposal.id
            );
        }
        VoiceLiveEvent::UserTranscript { text, partial } => {
            if !partial {
                println!("you: {text}");
            }
        }
        VoiceLiveEvent::AssistantTranscript { text, partial } => {
            if !partial {
                println!("minutes: {text}");
            }
        }
        VoiceLiveEvent::ToolCall { name, args } => {
            let args = serde_json::to_string(args).unwrap_or_default();
            println!("  -> {name} {args}");
        }
        VoiceLiveEvent::ToolResult {
            name,
            ms,
            chars,
            error,
        } => {
            let flag = if *error { " (error)" } else { "" };
            println!("  <- {name} {ms} ms, {chars} chars{flag}");
        }
        VoiceLiveEvent::Level { .. }
        | VoiceLiveEvent::PlaybackLevel { .. }
        | VoiceLiveEvent::OutputDevice { .. } => {}
        VoiceLiveEvent::Closed { reason } => println!("[closed] {reason}"),
    }
}

fn cmd_note(text: &str, meeting: Option<&Path>, config: &Config) -> Result<()> {
    if let Some(meeting_path) = meeting {
        if !assistant_policy_allows_restricted_content() {
            anyhow::bail!("meeting mutation is unavailable under the active assistant policy");
        }
        // Post-meeting annotation
        let authorized = read_direct_meeting(meeting_path, config)?;
        // Keep the path-based legacy writer behind an exact sink-time check.
        // The central snapshot already rejects links/escapes/malformed policy.
        reauthorize_direct_meeting_exact(&authorized, config)?;
        minutes_core::notes::annotate_meeting(&authorized.path, text)
            .map_err(|e| anyhow::anyhow!("{}", e))?;
        eprintln!("Note added to {}", authorized.path.display());
    } else {
        // An assistant note has a narrower sink than the human CLI: it may
        // annotate a live captured recording but can never become a typed
        // marker in a no-capture sensitive session.
        let result = if assistant_policy_allows_restricted_content() {
            minutes_core::notes::add_note(text)
        } else {
            minutes_core::notes::add_recording_note(text)
        };
        match result {
            Ok(line) => eprintln!("{}", line),
            Err(e) => anyhow::bail!("{}", e),
        }
    }
    Ok(())
}

fn cmd_sensitive(action: SensitiveAction, config: &Config) -> Result<()> {
    match action {
        SensitiveAction::Start { title } => {
            let session = minutes_core::sensitive::start_until_stopped(title.as_deref())
                .map_err(|error| anyhow::anyhow!("{}", error))?;
            eprintln!(
                "Sensitive meeting started: {}. Add markers with `minutes note \"...\"`.",
                session.title
            );
            Ok(())
        }
        SensitiveAction::Stop => {
            let debrief = if std::io::stdin().is_terminal() {
                Some(prompt_sensitive_debrief()?)
            } else {
                None
            };
            let result = minutes_core::sensitive::stop(debrief, config)
                .map_err(|error| anyhow::anyhow!("{}", error))?;
            eprintln!("Sensitive meeting saved: {}", result.path.display());
            if result.path.exists() && !std::io::stdin().is_terminal() {
                eprintln!(
                    "[minutes] Debrief pending. Run `/minutes-debrief` from your assistant when ready."
                );
            }
            Ok(())
        }
    }
}

fn prompt_sensitive_debrief() -> Result<minutes_core::sensitive::SensitiveDebrief> {
    eprintln!("Sensitive meeting debrief. Leave a prompt blank to skip it.");
    let summary = prompt_optional_line("Summary: ")?;
    let decisions = prompt_repeated_lines("Decision");
    let action_items = prompt_repeated_lines("Action item");
    Ok(minutes_core::sensitive::SensitiveDebrief {
        summary,
        decisions,
        action_items,
    })
}

fn prompt_optional_line(prompt: &str) -> Result<Option<String>> {
    eprint!("{}", prompt);
    std::io::stderr().flush()?;
    let mut input = String::new();
    std::io::stdin().read_line(&mut input)?;
    let trimmed = input.trim();
    if trimmed.is_empty() {
        Ok(None)
    } else {
        Ok(Some(trimmed.to_string()))
    }
}

fn prompt_repeated_lines(label: &str) -> Vec<String> {
    let mut values = Vec::new();
    loop {
        eprint!("{} (blank when done): ", label);
        let _ = std::io::stderr().flush();
        let mut input = String::new();
        if std::io::stdin().read_line(&mut input).is_err() {
            break;
        }
        let trimmed = input.trim();
        if trimmed.is_empty() {
            break;
        }
        values.push(trimmed.to_string());
    }
    values
}

fn capture_mode_from_str(mode: &str) -> Result<CaptureMode> {
    match mode {
        "meeting" => Ok(CaptureMode::Meeting),
        "quick-thought" => Ok(CaptureMode::QuickThought),
        other => anyhow::bail!(
            "unknown recording mode: {}. Use 'meeting' or 'quick-thought'.",
            other
        ),
    }
}

fn parse_recording_intent(intent: &str) -> Result<Option<RecordingIntent>> {
    match intent {
        "auto" => Ok(None),
        "memo" => Ok(Some(RecordingIntent::Memo)),
        "room" => Ok(Some(RecordingIntent::Room)),
        "call" => Ok(Some(RecordingIntent::Call)),
        other => anyhow::bail!(
            "unknown recording intent: {}. Use auto, memo, room, or call.",
            other
        ),
    }
}

fn cleanup_live_capture_state() {
    minutes_core::pid::remove().ok();
    minutes_core::pid::clear_recording_metadata().ok();
    minutes_core::notes::cleanup();
}

fn cleanup_failed_capture_state() -> bool {
    let preserve_for_recovery = !minutes_core::pid::interrupted_recording_files().is_empty();
    if !preserve_for_recovery {
        minutes_core::pid::clear_recording_metadata().ok();
        minutes_core::notes::cleanup();
    }
    minutes_core::pid::remove().ok();
    preserve_for_recovery
}

/// The config to record both sides of a call for `minutes live`, or why Live
/// has to stay on the microphone alone.
fn live_both_sides_config(config: &Config, device: Option<&str>) -> Result<Config, String> {
    let mut call_config = config.clone();
    resolve_recording_device_overrides(&mut call_config, &[], device.map(str::to_string), true)
        .map_err(|error| error.to_string())?;
    let preflight = minutes_core::capture::preflight_recording(
        CaptureMode::Meeting,
        Some(RecordingIntent::Call),
        false,
        &call_config,
    )?;
    live_both_sides_decision(config.live_transcript.recording_sidecar, &preflight)?;
    // The recording path refuses to start when the system-audio probe hears
    // only digital silence, because that also looks like a tap without
    // permission. Live is usually started before the call connects, so check
    // here and fall back to the microphone instead of exiting.
    check_meeting_system_audio_probe(CaptureMode::Meeting, None, &call_config).map_err(|_| {
        "Nothing is playing on this computer yet, so Minutes can't confirm it can hear the other side. Start `minutes live` once the call is connected."
            .to_string()
    })?;
    Ok(call_config)
}

/// Whether a call preflight lets Live record both sides with a live transcript.
fn live_both_sides_decision(
    recording_sidecar: bool,
    preflight: &minutes_core::capture::CapturePreflight,
) -> Result<(), String> {
    if !recording_sidecar {
        return Err(
            "Recording both sides needs the live transcript sidecar, and live_transcript.recording_sidecar is off."
                .into(),
        );
    }
    if !preflight.system_audio_ready {
        return Err(format!(
            "No system-audio route was found for '{}'.",
            preflight.input_device
        ));
    }
    if let Some(reason) = &preflight.blocking_reason {
        return Err(reason.clone());
    }
    Ok(())
}

/// Default tracing level for the CLI's own logs: `debug` with `--verbose`,
/// `warn` when stderr is a terminal (a person is watching), `info` otherwise.
fn default_app_log_level(verbose: bool, stderr_is_terminal: bool) -> &'static str {
    match (verbose, stderr_is_terminal) {
        (true, _) => "debug",
        (false, true) => "warn",
        (false, false) => "info",
    }
}

fn desktop_call_capture_workaround() -> &'static str {
    "For native dual-source call capture, use the Minutes desktop app. The published Homebrew cask/update feed is Apple Silicon-only right now, but Intel Macs on macOS 15+ can still build the desktop app from source (see README \"Desktop app\")."
}

fn normalize_source_override(source: Option<&str>) -> Option<String> {
    match source.map(str::trim) {
        Some("") | None => None,
        Some(value) if value.eq_ignore_ascii_case("default") => None,
        Some(value) => minutes_core::capture::canonicalize_input_device_setting(value),
    }
}

/// Whether call capture goes through the Core Audio process tap, which takes
/// the system output directly instead of a loopback input device.
fn call_uses_core_audio_tap(config: &Config) -> bool {
    matches!(
        minutes_core::system_audio_backend::configured_capture_backend(config),
        Ok(minutes_core::system_audio_backend::CaptureBackendKind::CoreAudioTap)
    )
}

/// Whether call capture records what Windows plays, with no loopback device.
fn call_uses_wasapi_loopback(config: &Config) -> bool {
    let Some(call) = configured_call_source(config) else {
        return false;
    };
    matches!(
        minutes_core::system_audio_backend::capture_backend_for_source(config, &call),
        Ok(minutes_core::system_audio_backend::CaptureBackendKind::WasapiLoopback)
    )
}

fn configured_call_source(config: &Config) -> Option<String> {
    let call = config.recording.sources.as_ref()?.call.as_deref()?.trim();
    (!call.is_empty()).then(|| call.to_string())
}

/// The call source for `--call` when no command-line source names one.
///
/// Windows can always record the default output, so detection always succeeds
/// there. It must not replace a source that the config names, or give a loopback
/// route to PocketStation, which needs the name of an application.
fn detect_call_source(config: &Config) -> Option<String> {
    if cfg!(target_os = "windows") {
        if let Some(configured) = configured_call_source(config) {
            return Some(configured);
        }
        if minutes_core::system_audio_backend::configured_capture_backend(config)
            == Ok(minutes_core::system_audio_backend::CaptureBackendKind::PocketStation)
        {
            return None;
        }
    }
    minutes_core::capture::detect_loopback_device()
}

fn resolve_recording_device_overrides(
    config: &mut Config,
    source: &[String],
    device: Option<String>,
    call: bool,
) -> Result<()> {
    if source.len() >= 2 {
        let voice = normalize_source_override(source.first().map(String::as_str));
        let call_source = normalize_source_override(source.get(1).map(String::as_str))
            .ok_or_else(|| anyhow::anyhow!("dual-source capture requires a call/system source"))?;
        config.recording.sources = Some(minutes_core::config::SourcesConfig {
            voice,
            call: Some(call_source),
        });
        config.recording.device = None;
        return Ok(());
    }

    if call {
        let voice = source
            .first()
            .map(String::as_str)
            .and_then(|value| normalize_source_override(Some(value)))
            .or(device.clone());
        // The Core Audio tap captures the default system output itself and
        // refuses a named loopback device, so it must not be swapped for one
        // that happens to be installed (MMAudio, BlackHole, a Teams driver).
        let call_source = if call_uses_core_audio_tap(config) {
            Some(minutes_core::system_audio_backend::CORE_AUDIO_TAP_CAPTURE_BACKEND.to_string())
        } else {
            detect_call_source(config)
        };
        if let Some(call_source) = call_source {
            config.recording.sources = Some(minutes_core::config::SourcesConfig {
                voice,
                call: Some(call_source),
            });
            config.recording.device = None;
            return Ok(());
        }
    }

    if !source.is_empty() {
        config.recording.sources = None;
        config.recording.device = normalize_source_override(source.first().map(String::as_str));
        return Ok(());
    }

    if let Some(dev) = device {
        config.recording.sources = None;
        config.recording.device = minutes_core::capture::canonicalize_input_device_setting(&dev);
        return Ok(());
    }

    if let Some(sources) = config.recording.sources.clone() {
        match (sources.voice.as_deref(), sources.call.as_deref()) {
            (Some(voice), Some(call)) => {
                config.recording.device = None;
                config.recording.sources = Some(minutes_core::config::SourcesConfig {
                    voice: normalize_source_override(Some(voice)),
                    call: Some(call.to_string()),
                });
            }
            (Some(voice), None) => {
                config.recording.sources = None;
                config.recording.device = normalize_source_override(Some(voice));
            }
            (None, Some(call)) => {
                config.recording.device = None;
                config.recording.sources = Some(minutes_core::config::SourcesConfig {
                    voice: None,
                    call: Some(call.to_string()),
                });
            }
            (None, None) => {
                config.recording.sources = None;
            }
        }
    }

    Ok(())
}

fn cmd_preflight_record(
    mode: &str,
    intent: &str,
    allow_degraded: bool,
    json: bool,
    config: &Config,
) -> Result<()> {
    let capture_mode = capture_mode_from_str(mode)?;
    let requested_intent = parse_recording_intent(intent)?;
    let preflight = minutes_core::capture::preflight_recording(
        capture_mode,
        requested_intent,
        allow_degraded,
        config,
    )
    .map_err(|error| anyhow::anyhow!("{}", error))?;

    if json {
        println!("{}", serde_json::to_string_pretty(&preflight)?);
    } else if let Some(reason) = &preflight.blocking_reason {
        anyhow::bail!("{}", reason);
    } else {
        println!(
            "{} intent ready on '{}'.",
            preflight.intent.as_str(),
            preflight.input_device
        );
        for warning in &preflight.warnings {
            eprintln!("warning: {}", warning);
        }
    }
    Ok(())
}

fn check_meeting_system_audio_probe(
    capture_mode: CaptureMode,
    skip_audio_probe: Option<&str>,
    config: &Config,
) -> Result<Option<minutes_core::markdown::RecordingHealth>> {
    if capture_mode != CaptureMode::Meeting {
        return Ok(None);
    }

    if minutes_core::capture::resolve_system_audio_probe_device(config)
        .map_err(|error| anyhow::anyhow!("{}", error))?
        .is_none()
    {
        if skip_audio_probe.is_some() {
            anyhow::bail!("--skip-audio-probe was provided, but no system-audio source is configured for this recording");
        }
        return Ok(None);
    }

    if let Some(reason) = skip_audio_probe {
        let reason = reason.trim();
        if reason.is_empty() {
            anyhow::bail!("--skip-audio-probe requires a non-empty reason");
        }
        eprintln!(
            "[minutes] System-audio readiness probe skipped for this recording: {}",
            reason
        );
        return Ok(Some(
            minutes_core::health::recording_health_for_skipped_system_audio_probe(reason),
        ));
    }

    match minutes_core::health::probe_system_audio_capture(config)
        .map_err(|error| anyhow::anyhow!("{}", error))?
    {
        None => Ok(None),
        Some((route, result)) if result.failure_kind.is_none() => {
            if let Some(device) = route.device_name.as_deref() {
                eprintln!(
                    "[minutes] System-audio readiness probe passed on '{}'.",
                    device
                );
            }
            Ok(None)
        }
        Some((route, result)) => {
            let health = minutes_core::health::recording_health_for_system_audio_probe_failure(
                Some(&route),
                &result,
            );
            let detail = health
                .capture_warnings
                .first()
                .map(|warning| warning.message.as_str())
                .unwrap_or("System-audio readiness probe failed.");
            anyhow::bail!(
                "{} Use --skip-audio-probe \"<reason>\" for this run only if you intentionally want to record despite this degraded system-audio signal.",
                detail
            );
        }
    }
}

/// Take the recording PID, or fail without touching the session files.
///
/// Checks, in order: no recording is running (`pid::create`), no sensitive
/// session started since the early check, and no interrupted recording left
/// audio behind. That last check has to come before the new session writes
/// its start stamp, consent, context or metadata. Otherwise those writes
/// replace the interrupted session's files and `minutes record --recover`
/// archives this failed attempt's sidecars instead of the originals.
fn claim_recording_slot() -> Result<()> {
    minutes_core::pid::create().map_err(|e| anyhow::anyhow!("{}", e))?;
    // Re-check sensitive-session exclusivity now that the recording PID (the
    // atomic flock anchor) is held: a sensitive session may have started in
    // the window between the early check and pid::create. With the PID held,
    // a concurrent sensitive start is blocked by its own recording check, so
    // this re-check closes the interleaving in both directions (review F3).
    // On conflict, release the PID and bail.
    if let Err(error) = minutes_core::sensitive::ensure_inactive_for_recording() {
        let _ = minutes_core::pid::remove();
        anyhow::bail!("{}", error);
    }
    // Checked with the PID held, so these files cannot belong to a live
    // capture. Release only the PID: the metadata on disk is the
    // interrupted session's and must stay for `--recover`.
    if let Some(leftover) = minutes_core::pid::interrupted_recording_files().first() {
        let _ = minutes_core::pid::remove();
        anyhow::bail!(
            "refusing to overwrite an existing recording at {}. Run `minutes record --recover` to preserve interrupted recording files before retrying.",
            leftover.display()
        );
    }
    Ok(())
}

#[allow(clippy::too_many_arguments)]
fn cmd_record(
    title: Option<String>,
    context: Option<String>,
    mode: &str,
    intent: &str,
    allow_degraded: bool,
    skip_audio_probe: Option<&str>,
    consent: Option<&str>,
    consent_notice: Option<&str>,
    template_slug: Option<String>,
    config: &Config,
) -> Result<()> {
    // Ensure directories exist
    config.ensure_dirs()?;
    let capture_mode = capture_mode_from_str(mode)?;
    let requested_intent = parse_recording_intent(intent)?;
    let status = program_status::ProgramStatus::from_config(config);

    minutes_core::sensitive::ensure_inactive_for_recording()?;
    let preflight = minutes_core::capture::preflight_recording(
        capture_mode,
        requested_intent,
        allow_degraded,
        config,
    )
    .map_err(|error| anyhow::anyhow!("{}", error))?;
    if let Some(reason) = &preflight.blocking_reason {
        anyhow::bail!("{}", reason);
    }
    for warning in &preflight.warnings {
        eprintln!("[minutes] {}", warning);
    }

    let startup_recording_health = minutes_core::sensitive::with_inactive_for_recording(|| {
        check_meeting_system_audio_probe(capture_mode, skip_audio_probe, config)
    })?;

    // Check for conflicting live transcript session. `inspect_pid_file` so a
    // standalone session holding the PID under a mandatory Windows lock is seen —
    // otherwise a recording could start alongside it and clobber the shared
    // `live-transcript.jsonl`. See #258.
    let lt_pid = minutes_core::pid::live_transcript_pid_path();
    if minutes_core::pid::inspect_pid_file(&lt_pid).is_active() {
        anyhow::bail!("live transcript in progress — run `minutes stop` first");
    }

    // Dictation holds the microphone for a continuous utterance; `dictate`
    // refuses to start during a recording, so recording must refuse during
    // dictation — otherwise a keybind press mid-dictation starts a capture
    // fighting for the mic the user is actively speaking into.
    let dict_pid = minutes_core::pid::dictation_pid_path();
    if minutes_core::pid::inspect_pid_file(&dict_pid).is_active() {
        anyhow::bail!("dictation in progress — stop it where it started");
    }
    // Same reason for a voice session: it holds the microphone for a live
    // conversation, and `minutes talk` can be running in another terminal or
    // inside the menu-bar app.
    let voice_pid = minutes_core::pid::voice_pid_path();
    if minutes_core::pid::inspect_pid_file(&voice_pid).is_active() {
        anyhow::bail!("a voice session is open — close it before recording");
    }

    if minutes_core::transcribe::effective_transcription_engine(config) == "openai-compatible" {
        eprintln!(
            "[minutes] {}",
            minutes_core::transcribe::remote_transcription_notice(config)
        );
    }
    let recording_consent = if capture_mode == CaptureMode::Meeting {
        if minutes_core::transcribe::effective_transcription_engine(config) != "openai-compatible" {
            eprintln!("Recording + transcribing locally — audio stays on your device.");
        }
        let resolved = prepare_recording_consent(
            config,
            consent,
            consent_notice,
            std::io::stdin().is_terminal(),
            || {
                status.report(
                    program_status::State::BlockedOnQuestion,
                    None,
                    "Waiting for consent confirmation",
                );
                prompt_for_recording_consent()
            },
        )?;
        if let Some(warning) = resolved.warning.as_deref() {
            eprintln!("[minutes] {}", warning);
        }
        if let Some(script) = resolved.reminder.as_deref() {
            eprintln!("[minutes] Reminder: ensure everyone present consents where required.");
            eprintln!("[minutes] Disclosure script: {}", script);
        }
        Some(resolved)
    } else {
        None
    };

    let recording_started_at = Local::now();
    claim_recording_slot()?;
    let context_session_id = minutes_core::desktop_context::maybe_start_capture_session(
        &config.desktop_context,
        config.screen_context.enabled,
        capture_mode,
        title.clone(),
        recording_started_at,
    );
    minutes_core::pid::write_recording_metadata_with_context(
        capture_mode,
        context_session_id.as_deref(),
        config,
    )
    .ok();
    let _desktop_context_collector = context_session_id.as_ref().and_then(|session_id| {
        match minutes_core::desktop_context::DesktopContextCollector::start(
            session_id.clone(),
            minutes_core::desktop_context::DesktopContextSessionKind::Recording,
            config.desktop_context.clone(),
        ) {
            Ok(collector) => Some(collector),
            Err(error) => {
                tracing::warn!(error = %error, "desktop context collector unavailable for CLI recording");
                None
            }
        }
    });

    // Save recording start time (for timestamping notes)
    minutes_core::notes::save_recording_start()?;
    minutes_core::notes::clear_consent();
    if let Some(recording_consent) = recording_consent.as_ref() {
        minutes_core::notes::save_consent(
            Some(recording_consent.basis),
            recording_consent.notice.as_deref(),
        )?;
    }

    // Save pre-meeting context if provided
    if let Some(ref ctx) = context {
        minutes_core::notes::save_context(ctx)?;
        eprintln!("Context saved: {}", ctx);
    }

    // Harness workspace session (RFC 0009): meetings only, best-effort, and
    // never allowed to block or fail capture. Dropping the guard on an error
    // path still archives `live/`.
    let workspace_guard = if capture_mode == CaptureMode::Meeting {
        minutes_core::workspace::CaptureWorkspaceGuard::begin(
            config,
            minutes_core::workspace::SessionStart {
                session_id: context_session_id.clone(),
                title: title.clone(),
                language: config.transcription.language.clone(),
                context: context.clone(),
                ..minutes_core::workspace::SessionStart::new(capture_mode)
            },
        )
    } else {
        minutes_core::workspace::CaptureWorkspaceGuard::disabled()
    };

    match capture_mode {
        CaptureMode::Meeting => {
            eprintln!("Recording meeting... (press Ctrl-C or run `minutes stop` to finish)");
            eprintln!("  Tip: add notes with `minutes note \"your note\"` in another terminal");
        }
        CaptureMode::QuickThought => {
            eprintln!("Recording quick thought... (press Ctrl-C or run `minutes stop` to finish)");
            eprintln!("  Tip: speak one idea clearly — it will save as a normal memo artifact");
        }
        CaptureMode::Dictation => {
            eprintln!("Use `minutes dictate` for dictation mode.");
        }
        CaptureMode::LiveTranscript => {
            eprintln!("Use `minutes live` for live transcript mode.");
        }
    }

    // Set up stop flag for signal handler (double Ctrl+C to force quit)
    let stop_flag = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
    let stop_clone = std::sync::Arc::clone(&stop_flag);
    ctrlc::set_handler(move || {
        if let InterruptAction::ForceExit(code) = handle_graceful_interrupt(
            &stop_clone,
            "Stopping recording... (Ctrl+C again to force quit)",
        ) {
            // Skip C++ static teardown: the interrupted work may still hold a
            // live whisper context on another thread (#998).
            minutes_core::exit_without_cxx_teardown(code);
        }
    })?;

    // Ignore SIGTERM — `minutes stop` uses sentinel file for graceful shutdown
    #[cfg(unix)]
    unsafe {
        libc::signal(libc::SIGTERM, libc::SIG_IGN);
    }

    // Record audio from default input device
    let wav_path = minutes_core::pid::current_wav_path();
    let mut capabilities = vec![
        "audio.capture".to_string(),
        format!("mode.{}", capture_mode.noun().replace(' ', "-")),
        format!("intent.{}", preflight.intent.as_str()),
    ];
    if config.live_transcript.recording_sidecar {
        capabilities.insert(1, "live.utterance.final".to_string());
    }
    let recording_ticker = status.start_elapsed(match capture_mode {
        CaptureMode::QuickThought => "Recording a memo",
        _ => "Recording",
    });
    let capture_result = minutes_core::capture::record_to_wav_with_lifecycle(
        &wav_path,
        stop_flag,
        config,
        Some(minutes_core::capture::RecordingStartedContext {
            session_id: context_session_id.clone(),
            source: "capture".into(),
            capabilities,
        }),
    );
    recording_ticker.stop();
    // Snapshot `live/notes.md` against the session and retire `live/` before
    // post-call processing reads notes.
    let workspace_stop = workspace_guard.finish();
    if let Some(snapshot) = workspace_stop.as_ref() {
        if let (Some(dir), false) = (
            snapshot.artifacts_dir.as_deref(),
            snapshot.artifacts.is_empty(),
        ) {
            eprintln!(
                "Preserved {} working artifact(s) from live/artifacts/ in {}",
                snapshot.artifacts.len(),
                dir.display()
            );
        }
    }
    if let Err(error) = capture_result {
        status.report(program_status::State::Error, None, "Recording failed");
        let preserve_for_recovery = cleanup_failed_capture_state();
        if preserve_for_recovery
            || matches!(&error, minutes_core::error::CaptureError::Io(io)
                if io.kind() == std::io::ErrorKind::AlreadyExists)
        {
            anyhow::bail!("{error}. Run `minutes record --recover` to preserve interrupted recording files before retrying.");
        }
        return Err(error.into());
    }
    status.report(program_status::State::Working, None, "Saving recording");
    let recording_finished_at = Local::now();
    // Notes plus the preserved-artifact list and human-confirmed speakers.
    let workspace_notes = workspace_stop
        .as_ref()
        .and_then(|snapshot| snapshot.processing_notes());
    let user_notes = minutes_core::workspace::merge_with_current_notes(
        minutes_core::notes::read_notes(),
        workspace_notes.as_deref(),
    );
    let pre_context = minutes_core::notes::read_context();
    let (consent, consent_notice) = if capture_mode == CaptureMode::Meeting {
        minutes_core::notes::load_consent()
    } else {
        (None, None)
    };
    // Don't block the stop path with a calendar query (can take 10s if Calendar.app hangs).
    // The pipeline already falls back to events_overlapping_now() during background processing.
    let calendar_event = None;
    let queued = (|| -> Result<(minutes_core::jobs::ProcessingJob, String)> {
        let job = minutes_core::jobs::queue_live_capture_with_recording_health(
            capture_mode,
            title.clone(),
            &wav_path,
            user_notes,
            pre_context,
            Some(recording_started_at),
            Some(recording_finished_at),
            context_session_id.clone(),
            calendar_event,
            template_slug.clone(),
            consent,
            consent_notice,
            startup_recording_health.clone(),
        )?;

        let queued_result = serde_json::to_string_pretty(&serde_json::json!({
            "status": "queued",
            "job_id": job.id,
            "title": job.title,
            "mode": mode,
        }))?;

        if let Err(error) = std::fs::write(minutes_core::pid::last_result_path(), &queued_result) {
            tracing::warn!(error = %error, "failed to persist queued result summary");
        }

        minutes_core::pid::set_processing_status(
            job.stage.as_deref(),
            Some(capture_mode),
            job.title.as_deref(),
            Some(&job.id),
            minutes_core::jobs::active_job_count(),
        )
        .ok();

        spawn_queue_worker();
        Ok((job, queued_result))
    })();

    if let Err(error) = &queued {
        if let Some(session_id) = context_session_id.as_deref() {
            if let Err(mark_error) = minutes_core::context_store::mark_capture_session_failed(
                session_id,
                Some(recording_finished_at),
                &error.to_string(),
                None,
            ) {
                tracing::warn!(
                    session_id,
                    error = %mark_error,
                    "failed to mark context session after queue error"
                );
            }
        }
    }

    cleanup_live_capture_state();

    let (job, queued_result) = match queued {
        Ok(queued) => queued,
        Err(error) => {
            status.report(
                program_status::State::Error,
                None,
                "Recording saved, but processing could not be queued",
            );
            return Err(error);
        }
    };
    status.report(
        program_status::State::Done,
        None,
        "Recording saved; processing in the background",
    );
    eprintln!(
        "Queued {} processing{}.",
        capture_mode.noun(),
        job.title
            .as_ref()
            .map(|title| format!(" for {}", title))
            .unwrap_or_default()
    );
    println!("{}", queued_result);

    Ok(())
}

fn spawn_queue_worker() {
    if minutes_core::jobs::worker_active() {
        return;
    }

    if let Err(error) = start_queue_worker() {
        let failure = format!("`minutes process-queue`: {error}");
        minutes_core::logging::log_error("queue-worker", "process-queue", &failure);
        eprintln!("{failure} — capture saved; run `minutes process-queue` to retry pending jobs");
    }
}

fn start_queue_worker() -> Result<()> {
    let exe = std::env::current_exe()?;
    let mut child = detached_command(&exe, &["process-queue"])
        .env(
            "RUST_LOG",
            std::env::var("RUST_LOG").unwrap_or_else(|_| "info".into()),
        )
        .spawn()?;
    wait_for_queue_worker(
        &mut child,
        &minutes_core::jobs::worker_pid_path(),
        std::time::Duration::from_secs(2),
    )
}

fn wait_for_queue_worker(
    child: &mut impl SessionChild,
    pid_path: &std::path::Path,
    timeout: std::time::Duration,
) -> Result<()> {
    let deadline = std::time::Instant::now() + timeout;
    loop {
        let exit_status = child.try_exit()?;
        // Any live owner is sufficient. On Windows the lock can hide its PID.
        if minutes_core::pid::inspect_pid_file(pid_path).is_active() {
            return Ok(());
        }
        match exit_status {
            // The worker can drain the queue and release the lock before polling.
            Some(status) if status.success() => return Ok(()),
            Some(status) => anyhow::bail!("queue worker exited during startup ({status})"),
            None if std::time::Instant::now() < deadline => {
                std::thread::sleep(std::time::Duration::from_millis(50))
            }
            None => return Ok(()),
        }
    }
}

fn cmd_mic_toggle(force_state: Option<&str>) -> Result<()> {
    let new_state = match force_state {
        Some("on") => minutes_core::streaming::set_mic_muted_with_sentinel(true),
        Some("off") => minutes_core::streaming::set_mic_muted_with_sentinel(false),
        _ => minutes_core::streaming::toggle_mic_mute_with_sentinel(),
    };
    if new_state {
        println!("mic muted — system audio still capturing");
    } else {
        println!("mic unmuted");
    }
    if !minutes_core::pid::status().recording {
        eprintln!(
            "[minutes] No active recording — the sentinel is set and will take effect on the next dual-source `minutes record`."
        );
    }
    Ok(())
}

/// Spawn a detached `minutes` subcommand. Compositor keybinds need the work
/// to outlive the invoking command, so the child gets null stdio and is left
/// running — same pattern as `spawn_queue_worker`.
fn spawn_detached_minutes(args: &[&str]) -> Result<std::process::Child> {
    let exe = std::env::current_exe()?;
    spawn_detached(&exe, args)
}

/// A Command for a detached helper process: null stdio and, on Unix, its own
/// process group. Null stdio alone is not enough — a kill of the caller's
/// process group (compositor exec wrappers reaping keybind jobs, session
/// teardown) takes a group-member child down with it.
fn detached_command(exe: &std::path::Path, args: &[&str]) -> std::process::Command {
    let mut command = std::process::Command::new(exe);
    command
        .args(args)
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null());
    #[cfg(unix)]
    {
        use std::os::unix::process::CommandExt;
        command.process_group(0);
    }
    command
}

fn spawn_detached(exe: &std::path::Path, args: &[&str]) -> Result<std::process::Child> {
    detached_command(exe, args).spawn().map_err(|e| {
        anyhow::anyhow!(
            "failed to launch `{} {}`: {}",
            exe.display(),
            args.join(" "),
            e
        )
    })
}

/// Spawn a detached session and confirm it did not die during startup. The
/// child has no terminal, so a fast failure (no mic, missing model) would
/// otherwise be invisible: give it a moment to write its PID file and bail
/// only when the process actually exits. A live-but-quiet child at the
/// deadline is still starting — meeting-mode `record` probes system audio
/// for several seconds before writing its PID file — so it is not a failure.
/// Real failures are logged to `~/.minutes/logs/minutes.log`.
fn spawn_session(args: &[&str], pid_path: &std::path::Path, label: &str) -> Result<SessionStart> {
    let mut child = spawn_detached_minutes(args)?;
    match wait_for_session(&mut child, pid_path, std::time::Duration::from_secs(2)) {
        Ok(state) => Ok(state),
        Err(error) => {
            let failure = format!("`minutes {label}`: {error}");
            minutes_core::logging::log_error("toggle-spawn", label, &failure);
            anyhow::bail!("{failure} — see ~/.minutes/logs/minutes.log")
        }
    }
}

/// How a spawned session announced itself within the startup window.
#[derive(Debug)]
enum SessionStart {
    /// The session PID file went active — startup confirmed.
    Ready,
    /// The child is alive, but its ownership of the PID file is unconfirmed.
    StillStarting,
}

impl SessionStart {
    fn message(&self, session: &str, toggle: &str) -> String {
        match self {
            Self::Ready => format!("{session} started — run `{toggle}` again to stop."),
            Self::StillStarting => format!("{session} is still starting."),
        }
    }
}

/// Wait for the child to write its session PID file, bail early if the
/// process exits, and return [`SessionStart::StillStarting`] when the window
/// elapses with the child alive. An active PID file owned by a *different*
/// process means another session won the race — our child will exit on the
/// file lock, so claim that, not success.
fn wait_for_session(
    child: &mut impl SessionChild,
    pid_path: &std::path::Path,
    timeout: std::time::Duration,
) -> Result<SessionStart> {
    use minutes_core::pid::PidFileState;
    let deadline = std::time::Instant::now() + timeout;
    loop {
        match minutes_core::pid::inspect_pid_file(pid_path) {
            PidFileState::Active(pid) if pid == child.id() => return Ok(SessionStart::Ready),
            PidFileState::Active(other) => {
                anyhow::bail!("another session (PID {other}) started first")
            }
            // A Windows lock proves liveness, but the owner could have won a
            // race after preflight. Keep watching our child for an early exit.
            PidFileState::LockedAlive | PidFileState::Inactive => {}
        }
        match child.try_exit()? {
            Some(status) => anyhow::bail!("child exited during startup ({status})"),
            None if std::time::Instant::now() < deadline => {
                std::thread::sleep(std::time::Duration::from_millis(50))
            }
            None => return Ok(SessionStart::StillStarting),
        }
    }
}

/// The slice of [`std::process::Child`] startup verification needs, so tests
/// can stand in for a real process.
trait SessionChild {
    fn try_exit(&mut self) -> std::io::Result<Option<std::process::ExitStatus>>;
    fn id(&self) -> u32;
}

impl SessionChild for std::process::Child {
    fn try_exit(&mut self) -> std::io::Result<Option<std::process::ExitStatus>> {
        self.try_wait()
    }

    fn id(&self) -> u32 {
        self.id()
    }
}

fn cmd_toggle_recording(mode: &str, config: &Config) -> Result<()> {
    let recording_active = matches!(minutes_core::pid::check_recording(), Ok(Some(_)));
    let live_active =
        minutes_core::pid::inspect_pid_file(&minutes_core::pid::live_transcript_pid_path())
            .is_active();
    if recording_active || live_active {
        return cmd_stop(config);
    }

    // Fail loudly instead of spawning a `record` that immediately exits: from
    // a keybind there is no terminal to show the child's own error.
    let voice_pid = minutes_core::pid::voice_pid_path();
    if minutes_core::pid::inspect_pid_file(&voice_pid).is_active() {
        anyhow::bail!("a voice session is open — close it before recording");
    }
    let dict_pid = minutes_core::pid::dictation_pid_path();
    if minutes_core::pid::inspect_pid_file(&dict_pid).is_active() {
        anyhow::bail!("dictation in progress — stop it where it started");
    }
    minutes_core::sensitive::ensure_inactive_for_recording()
        .map_err(|error| anyhow::anyhow!("{}", error))?;

    if mode == "live" {
        let state = spawn_session(
            &["live"],
            &minutes_core::pid::live_transcript_pid_path(),
            "live",
        )?;
        println!(
            "{}",
            state.message("Live transcript", "minutes toggle-recording --mode live")
        );
    } else {
        let state = spawn_session(
            &["record", "--mode", mode],
            &minutes_core::pid::pid_path(),
            "record",
        )?;
        println!("{}", state.message("Recording", "minutes toggle-recording"));
    }
    Ok(())
}

fn cmd_toggle_dictation() -> Result<()> {
    let dict_state = minutes_core::pid::inspect_pid_file(&minutes_core::pid::dictation_pid_path());
    match dict_state.pid() {
        Some(pid) => return stop_running_dictation(pid),
        None if dict_state.is_active() => {
            anyhow::bail!("a dictation session is already running — stop it where it started")
        }
        None => {}
    }

    // Same conflicts the spawned `dictate` would report — surface them here,
    // where the caller can see them.
    if matches!(minutes_core::pid::check_recording(), Ok(Some(_))) {
        anyhow::bail!("a recording is in progress — dictation can't start");
    }
    let lt_pid = minutes_core::pid::live_transcript_pid_path();
    if minutes_core::pid::inspect_pid_file(&lt_pid).is_active() {
        anyhow::bail!("a live transcript is in progress — dictation can't start");
    }
    let voice_pid = minutes_core::pid::voice_pid_path();
    if minutes_core::pid::inspect_pid_file(&voice_pid).is_active() {
        anyhow::bail!("a voice session is open — dictation can't start");
    }
    minutes_core::sensitive::ensure_inactive_for_recording()
        .map_err(|error| anyhow::anyhow!("{}", error))?;

    let state = spawn_session(
        &["dictate"],
        &minutes_core::pid::dictation_pid_path(),
        "dictate",
    )?;
    println!("{}", state.message("Dictation", "minutes toggle-dictation"));
    Ok(())
}

/// Liveness via `kill(pid, 0)`: success and EPERM both mean the process
/// exists; only ESRCH means it is gone.
#[cfg(unix)]
fn process_alive(pid: u32) -> bool {
    if unsafe { libc::kill(pid as i32, 0) } == 0 {
        return true;
    }
    std::io::Error::last_os_error().raw_os_error() != Some(libc::ESRCH)
}

/// Wait for a signaled session to actually exit. A quick re-toggle must not
/// meet a session that is dying but still holds its PID file and reports a
/// misleading "stop it where it started".
#[cfg(unix)]
fn wait_for_exit(pid: u32, timeout: std::time::Duration) -> bool {
    let deadline = std::time::Instant::now() + timeout;
    while std::time::Instant::now() < deadline && process_alive(pid) {
        std::thread::sleep(std::time::Duration::from_millis(50));
    }
    !process_alive(pid)
}

/// Stop a running dictation session. The dictation PID file is shared with
/// the desktop app, whose process must never receive SIGINT — signal the
/// owner only after confirming it runs this same CLI binary.
#[cfg(unix)]
fn stop_running_dictation(pid: u32) -> Result<()> {
    if dictation_owner_is_cli(pid) {
        // `minutes dictate` installs a ctrlc handler, so SIGINT takes the same
        // graceful path as Ctrl-C in its terminal.
        let rc = unsafe { libc::kill(pid as i32, libc::SIGINT) };
        if rc != 0 {
            anyhow::bail!("failed to stop dictation process {pid}");
        }
        if wait_for_exit(pid, std::time::Duration::from_secs(2)) {
            println!("Dictation stopped.");
        } else {
            // The graceful path flushes audio and writes the note before
            // dying, which can outlive the wait — report the signal was
            // delivered, not that the session is gone.
            println!("Sent stop signal to dictation (PID {pid}) — still finishing.");
        }
        return Ok(());
    }
    eprintln!("A dictation session is already running in the app — stop it there.");
    Ok(())
}

#[cfg(not(unix))]
fn stop_running_dictation(_pid: u32) -> Result<()> {
    anyhow::bail!("a dictation session is already running — stop it where it started")
}

/// The dictation PID file is shared with the desktop app, and a reused PID
/// can point at a different `minutes` subcommand (`record`, `live`) — so the
/// owner must be a `dictate` invocation of this same binary, verified from
/// its full command line rather than just the executable name.
#[cfg(unix)]
fn dictation_owner_is_cli(pid: u32) -> bool {
    let Some(own_name) = own_exe_name() else {
        return false;
    };
    let Some(args) = process_args(pid) else {
        return false;
    };
    args_indicate_dictate(&args, &own_name)
}

#[cfg(unix)]
fn own_exe_name() -> Option<String> {
    std::env::current_exe()
        .ok()?
        .file_name()
        .map(|name| name.to_string_lossy().into_owned())
}

#[cfg(target_os = "linux")]
fn process_args(pid: u32) -> Option<Vec<String>> {
    let raw = std::fs::read(format!("/proc/{pid}/cmdline")).ok()?;
    Some(
        raw.split(|byte| *byte == 0)
            .filter(|arg| !arg.is_empty())
            .map(|arg| String::from_utf8_lossy(arg).into_owned())
            .collect(),
    )
}

#[cfg(all(unix, not(target_os = "linux")))]
fn process_args(pid: u32) -> Option<Vec<String>> {
    let output = std::process::Command::new("ps")
        .args(["-o", "args=", "-p", &pid.to_string()])
        .output()
        .ok()?;
    if !output.status.success() {
        return None;
    }
    Some(
        String::from_utf8_lossy(&output.stdout)
            .split_whitespace()
            .map(String::from)
            .collect(),
    )
}

/// `argv[0]` must be this binary and the first non-flag argument must be the
/// `dictate` subcommand (global flags like `-v` may precede it; option values
/// like `--title dictate` must not count).
#[cfg(unix)]
fn args_indicate_dictate(args: &[String], own_name: &str) -> bool {
    let exe_matches = args
        .first()
        .and_then(|arg0| std::path::Path::new(arg0).file_name())
        .is_some_and(|name| name.to_string_lossy() == own_name);
    exe_matches
        && args[1..]
            .iter()
            .find(|arg| !arg.starts_with('-'))
            .is_some_and(|arg| arg == "dictate")
}

fn cmd_stop(_config: &Config) -> Result<()> {
    match minutes_core::pid::check_recording() {
        Ok(Some(pid)) => {
            let capture_mode = minutes_core::pid::read_recording_metadata()
                .map(|meta| meta.mode)
                .unwrap_or(CaptureMode::Meeting);
            eprintln!("Stopping recording (PID {})...", pid);

            // The sentinel is the whole stop. Every recorder polls it; `minutes
            // record` ignores SIGTERM, and a desktop app recording in-process is
            // killed by it before the recording is finalized (#1271).
            minutes_core::pid::write_stop_sentinel_for(pid)
                .map_err(|e| anyhow::anyhow!("failed to write stop sentinel: {}", e))?;

            // Poll for PID file removal with progress feedback
            let timeout = std::time::Duration::from_secs(120);
            let start = std::time::Instant::now();
            eprint!("Processing {}", capture_mode.noun());
            while minutes_core::pid::check_recording()? == Some(pid) && start.elapsed() < timeout {
                std::thread::sleep(std::time::Duration::from_secs(1));
                eprint!(".");
            }
            eprintln!();

            if minutes_core::pid::check_recording()? == Some(pid) {
                anyhow::bail!("recording process did not stop within 120 seconds");
            }

            // Read result from the recording process
            let result_path = minutes_core::pid::last_result_path();
            if result_path.exists() {
                let result = std::fs::read_to_string(&result_path)?;
                println!("{}", result);
                std::fs::remove_file(&result_path).ok();

                // Graph consumers project the newly written Markdown on use.
            } else {
                let active_jobs = minutes_core::jobs::active_jobs();
                if let Some(job) = active_jobs.first() {
                    println!(
                        "{}",
                        serde_json::to_string_pretty(&serde_json::json!({
                            "status": "queued",
                            "job_id": job.id,
                            "title": job.title,
                            "mode": job.mode,
                        }))?
                    );
                } else {
                    eprintln!("Recording stopped but no result file found.");
                }
            }

            Ok(())
        }
        Ok(None) => {
            // No batch recording — check for live transcript session.
            // `inspect_pid_file` so a session holding the PID under a mandatory
            // Windows lock is detected (the PID is unreadable there, but the stop
            // sentinel — polled inline by the live loop — stops it on any
            // platform). See #258.
            let lt_pid_path = minutes_core::pid::live_transcript_pid_path();
            let lt_state = minutes_core::pid::inspect_pid_file(&lt_pid_path);
            if lt_state.is_active() {
                match lt_state.pid() {
                    Some(pid) => eprintln!("Stopping live transcript (PID {})...", pid),
                    None => eprintln!("Stopping live transcript..."),
                }
                // Sentinel only, as for a recording above: a desktop app running
                // Live in-process would be killed by SIGTERM (#1271).
                minutes_core::pid::write_stop_sentinel_for_session(lt_state.pid())
                    .map_err(|e| anyhow::anyhow!("failed to write stop sentinel: {}", e))?;
                // Poll for PID removal
                let start = std::time::Instant::now();
                eprint!("Finalizing live transcript");
                while lt_pid_path.exists() && start.elapsed() < std::time::Duration::from_secs(30) {
                    std::thread::sleep(std::time::Duration::from_millis(500));
                    eprint!(".");
                }
                eprintln!();
                if lt_pid_path.exists() {
                    anyhow::bail!("live transcript process did not stop within 30 seconds");
                }
                eprintln!("Live transcript stopped.");
                Ok(())
            } else {
                // The recording shortcut and MCP stop_recording tool use this
                // path. Keep dictation shutdown an explicit operator action.
                if minutes_core::pid::inspect_pid_file(&minutes_core::pid::dictation_pid_path())
                    .is_active()
                {
                    anyhow::bail!(
                        "dictation in progress — run `minutes stop --dictation` for CLI dictation or stop it in the app"
                    );
                }
                let voice_pid = minutes_core::pid::voice_pid_path();
                if minutes_core::pid::inspect_pid_file(&voice_pid).is_active() {
                    anyhow::bail!("a voice session is open — close it where it started");
                }
                if let Some(session) = minutes_core::sensitive::active_session() {
                    anyhow::bail!(
                        "sensitive meeting in progress ({}) — end it with `minutes sensitive stop`",
                        session.title
                    );
                }
                eprintln!("No recording or live transcript in progress.");
                Ok(())
            }
        }
        Err(e) => Err(anyhow::anyhow!("{}", e)),
    }
}

fn cmd_stop_dictation() -> Result<()> {
    let state = minutes_core::pid::inspect_pid_file(&minutes_core::pid::dictation_pid_path());
    match state {
        minutes_core::pid::PidFileState::Active(pid) => stop_running_dictation(pid),
        minutes_core::pid::PidFileState::LockedAlive => {
            anyhow::bail!("dictation in progress — stop it where it started");
        }
        minutes_core::pid::PidFileState::Inactive => {
            anyhow::bail!("No dictation in progress.");
        }
    }
}

fn cmd_process_queue(config: &Config) -> Result<()> {
    minutes_core::jobs::process_pending_jobs(config, |_| {})?;
    // Hooks run on a background thread, which ends when this process exits.
    minutes_core::hooks::drain(minutes_core::hooks::HOOK_DEADLINE);
    Ok(())
}

fn cmd_policy_audit() -> Result<()> {
    const MAX_RECORD_BYTES: u64 = 16 * 1024;
    let mut record = Vec::new();
    std::io::stdin()
        .take(MAX_RECORD_BYTES + 1)
        .read_to_end(&mut record)?;
    if record.len() as u64 > MAX_RECORD_BYTES {
        anyhow::bail!("restricted override audit record exceeded its bounded size");
    }
    minutes_core::policy_fs::append_restricted_override_audit(&record)
        .map_err(|_| anyhow::anyhow!("restricted override audit append failed"))
}

fn cmd_status() -> Result<()> {
    use minutes_core::pid;

    #[derive(serde::Serialize)]
    struct CliStatus {
        #[serde(flatten)]
        recording: pid::RecordingStatus,
        dictation: bool,
        live_transcript: bool,
        voice_session: bool,
        sensitive_meeting: bool,
    }

    let status = pid::status();
    let json = if assistant_policy_allows_restricted_content() {
        serde_json::to_string_pretty(&CliStatus {
            recording: status,
            dictation: pid::pid_file_is_active(&pid::dictation_pid_path()),
            live_transcript: pid::pid_file_is_active(&pid::live_transcript_pid_path()),
            voice_session: pid::pid_file_is_active(&pid::voice_pid_path()),
            sensitive_meeting: minutes_core::sensitive::status_is_active(),
        })?
    } else {
        serde_json::to_string_pretty(&assistant_safe_status(&status))?
    };
    println!("{}", json);
    Ok(())
}

fn assistant_safe_status(status: &minutes_core::pid::RecordingStatus) -> serde_json::Value {
    serde_json::json!({
        "recording": status.recording,
        "processing": status.processing,
        "processing_stage": assistant_safe_processing_stage(status.processing_stage.as_deref()),
        "recording_mode": status.recording_mode,
        "processing_job_count": status.processing_job_count,
    })
}

fn assistant_safe_processing_stage(value: Option<&str>) -> Option<&'static str> {
    let normalized = value?
        .chars()
        .filter(|character| character.is_ascii_alphanumeric())
        .flat_map(char::to_lowercase)
        .collect::<String>();
    match normalized.as_str() {
        "queuedforprocessing" => Some("Queued for processing"),
        "transcribing" | "transcribingaudio" | "transcribingmeeting" => Some("Transcribing"),
        "transcriptready" | "transcriptreadyenrichingartifact" => Some("Transcript ready"),
        "separatingspeakers" => Some("Separating speakers"),
        "generatingsummary" => Some("Generating summary"),
        "saving" | "savingartifact" => Some("Saving"),
        "needsreview" | "needsreviewrawcapturepreserved" => Some("Needs review"),
        "processingfailed" => Some("Failed"),
        _ => None,
    }
}

fn cmd_jobs(include_terminal: bool, json_mode: bool, limit: usize) -> Result<()> {
    let jobs = minutes_core::jobs::display_jobs(Some(limit), include_terminal);

    if !assistant_policy_allows_restricted_content() {
        let jobs = assistant_safe_jobs(&jobs);
        if json_mode {
            println!("{}", serde_json::to_string_pretty(&jobs)?);
        } else if jobs.is_empty() {
            println!("No processing jobs.");
        } else {
            for job in jobs {
                println!(
                    "{}  {}  {}",
                    job["id"].as_str().unwrap_or("job"),
                    job["state"].as_str().unwrap_or("unknown"),
                    job["stage"].as_str().unwrap_or("Processing")
                );
            }
        }
        return Ok(());
    }

    if json_mode {
        println!("{}", serde_json::to_string_pretty(&jobs)?);
        return Ok(());
    }

    if jobs.is_empty() {
        println!("No processing jobs.");
        return Ok(());
    }

    for job in jobs {
        let mode = match job.mode {
            CaptureMode::Meeting => "meeting",
            CaptureMode::QuickThought => "quick thought",
            CaptureMode::Dictation => "dictation",
            CaptureMode::LiveTranscript => "live transcript",
        };
        let title = job.title.unwrap_or_else(|| match job.mode {
            CaptureMode::Meeting => "Meeting recording".into(),
            CaptureMode::QuickThought => "Quick thought".into(),
            CaptureMode::Dictation => "Dictation".into(),
            CaptureMode::LiveTranscript => "Live transcript".into(),
        });
        let state = match job.state {
            minutes_core::jobs::JobState::Queued => "queued",
            minutes_core::jobs::JobState::Transcribing => "transcribing",
            minutes_core::jobs::JobState::TranscriptOnly => "transcript-ready",
            minutes_core::jobs::JobState::Diarizing => "diarizing",
            minutes_core::jobs::JobState::Summarizing => "summarizing",
            minutes_core::jobs::JobState::Saving => "saving",
            minutes_core::jobs::JobState::NeedsReview => "needs-review",
            minutes_core::jobs::JobState::Complete => "complete",
            minutes_core::jobs::JobState::Failed => "failed",
        };

        println!("{}  {}  {}", job.id, state, title);
        println!("  mode: {}", mode);
        if let Some(stage) = job.stage {
            println!("  stage: {}", stage);
        }
        if let Some(path) = job.output_path {
            println!("  output: {}", path);
        }
        if let Some(words) = job.word_count {
            println!("  words: {}", words);
        }
        if let Some(error) = job.error {
            println!("  error: {}", error);
        }
        println!("  created: {}", job.created_at.to_rfc3339());
        println!("  audio: {}", job.audio_path);
        println!();
    }

    Ok(())
}

fn assistant_safe_jobs(jobs: &[minutes_core::jobs::ProcessingJob]) -> Vec<serde_json::Value> {
    jobs.iter()
        .enumerate()
        .map(|(index, job)| {
            let id = if assistant_safe_job_id(&job.id) {
                job.id.clone()
            } else {
                format!("job-{}", index + 1)
            };
            serde_json::json!({
                "id": id,
                "state": job.state,
                "stage": job.state.default_stage(),
            })
        })
        .collect()
}

fn assistant_safe_job_id(value: &str) -> bool {
    let mut parts = value.split('-');
    matches!(parts.next(), Some("job"))
        && matches!(parts.next(), Some(timestamp) if timestamp.len() == 17 && timestamp.bytes().all(|byte| byte.is_ascii_digit()))
        && matches!(parts.next(), Some(pid) if !pid.is_empty() && pid.bytes().all(|byte| byte.is_ascii_digit()))
        && matches!(parts.next(), Some(counter) if !counter.is_empty() && counter.bytes().all(|byte| byte.is_ascii_digit()))
        && parts.next().is_none()
}

fn automation_runs_dir() -> PathBuf {
    Config::minutes_dir().join("automation-runs")
}

fn build_weekly_summary_markdown(config: &Config) -> Result<String> {
    let since = (Local::now() - chrono::Duration::days(7)).to_rfc3339();
    let filters = minutes_core::search::SearchFilters {
        content_type: None,
        since: Some(since),
        attendee: None,
        intent_kind: None,
        owner: None,
        recorded_by: None,
        include_restricted: false,
    };

    let meetings = minutes_core::search::search("", config, &filters)?;
    let consistency = minutes_core::search::consistency_report(config, None, 7)?;
    let open_actions = minutes_core::search::find_open_actions(config, None, false)?;

    let recent_titles = if meetings.is_empty() {
        "- No meetings or memos in the last 7 days.".to_string()
    } else {
        meetings
            .iter()
            .take(6)
            .map(|meeting| format!("- {} ({})", meeting.title, meeting.date))
            .collect::<Vec<_>>()
            .join("\n")
    };
    let decision_conflicts = if consistency.decision_conflicts.is_empty() {
        "- No conflicting decision arcs detected.".to_string()
    } else {
        consistency
            .decision_conflicts
            .iter()
            .take(5)
            .map(|conflict| format!("- {} -> {}", conflict.topic, conflict.latest.what))
            .collect::<Vec<_>>()
            .join("\n")
    };
    let stale_commitments = if consistency.stale_commitments.is_empty() {
        "- No stale commitments detected.".to_string()
    } else {
        consistency
            .stale_commitments
            .iter()
            .take(5)
            .map(|item| {
                format!(
                    "- {}{}",
                    item.entry.what,
                    item.entry
                        .who
                        .as_ref()
                        .map(|who| format!(" ({who})"))
                        .unwrap_or_default()
                )
            })
            .collect::<Vec<_>>()
            .join("\n")
    };
    let open_actions_block = if open_actions.is_empty() {
        "- No open action items found.".to_string()
    } else {
        open_actions
            .iter()
            .take(6)
            .map(|item| {
                format!(
                    "- {}: {}{}",
                    item.assignee,
                    item.task,
                    item.due
                        .as_ref()
                        .map(|due| format!(" (due {due})"))
                        .unwrap_or_default()
                )
            })
            .collect::<Vec<_>>()
            .join("\n")
    };

    Ok(format!(
        "# Weekly Summary\n\n## Volume\n\n- {} meeting or memo artifact(s) in the last 7 days.\n\n## Recent Meetings\n\n{}\n\n## Decision Arcs\n\n{}\n\n## Stale Commitments\n\n{}\n\n## Open Actions\n\n{}\n",
        meetings.len(),
        recent_titles,
        decision_conflicts,
        stale_commitments,
        open_actions_block
    ))
}

fn build_proactive_context_markdown(config: &Config) -> Result<String> {
    let since = (Local::now() - chrono::Duration::days(7)).to_rfc3339();
    let filters = minutes_core::search::SearchFilters {
        content_type: None,
        since: Some(since),
        attendee: None,
        intent_kind: None,
        owner: None,
        recorded_by: None,
        include_restricted: false,
    };
    let recent_results = minutes_core::search::search("", config, &filters)?;
    let recent_meetings = recent_results
        .iter()
        .filter(|item| item.content_type != "memo")
        .take(4)
        .map(|item| format!("- {} ({})", item.title, item.date))
        .collect::<Vec<_>>();
    let recent_memos = recent_results
        .iter()
        .filter(|item| item.content_type == "memo")
        .take(4)
        .map(|item| format!("- {} ({})", item.title, item.date))
        .collect::<Vec<_>>();
    let consistency = minutes_core::search::consistency_report(config, None, 7)?;
    let stale = consistency
        .stale_commitments
        .iter()
        .take(4)
        .map(|item| {
            format!(
                "- {}{}",
                item.entry.what,
                item.entry
                    .who
                    .as_ref()
                    .map(|who| format!(" ({who})"))
                    .unwrap_or_default()
            )
        })
        .collect::<Vec<_>>();

    Ok(format!(
        "# Proactive Context\n\n## Recent Meetings\n\n{}\n\n## Recent Memos\n\n{}\n\n## Stale Commitments\n\n{}\n",
        if recent_meetings.is_empty() { "- No recent meetings.".to_string() } else { recent_meetings.join("\n") },
        if recent_memos.is_empty() { "- No recent memos.".to_string() } else { recent_memos.join("\n") },
        if stale.is_empty() { "- No stale commitments.".to_string() } else { stale.join("\n") },
    ))
}

fn build_delivery_payload(
    kind: &str,
    target: &str,
    source_path: &Path,
    markdown: &str,
) -> Result<String> {
    let source = source_path.display().to_string();
    match target {
        "slack-json" => Ok(serde_json::to_string_pretty(&serde_json::json!({
            "delivery_target": "slack-json",
            "kind": kind,
            "source_artifact": source,
            "mode": "draft-only",
            "text": markdown,
        }))?),
        "email-markdown" => Ok(format!(
            "# Email Draft Payload\n\n- delivery_target: email-markdown\n- kind: {kind}\n- source_artifact: {source}\n- mode: draft-only\n\n## Body\n\n{markdown}"
        )),
        other => anyhow::bail!("unsupported delivery target: {}", other),
    }
}

fn cmd_automate(
    kind: &str,
    output: Option<PathBuf>,
    delivery_target: Option<&str>,
    json: bool,
    config: &Config,
) -> Result<()> {
    let markdown = match kind {
        "weekly-summary" => build_weekly_summary_markdown(config)?,
        "proactive-context" => build_proactive_context_markdown(config)?,
        other => anyhow::bail!("unsupported automation kind: {}", other),
    };

    let output_path = output.unwrap_or_else(|| {
        automation_runs_dir().join(format!(
            "{}-{}.md",
            Local::now().format("%Y-%m-%d-%H%M%S"),
            kind
        ))
    });
    if let Some(parent) = output_path.parent() {
        std::fs::create_dir_all(parent)?;
    }
    std::fs::write(&output_path, markdown)?;

    let delivery_payload_path = if let Some(target) = delivery_target {
        let ext = if target == "slack-json" {
            "delivery.json"
        } else {
            "delivery.md"
        };
        let payload_path = output_path.with_extension(ext);
        let payload = build_delivery_payload(
            kind,
            target,
            &output_path,
            &std::fs::read_to_string(&output_path)?,
        )?;
        std::fs::write(&payload_path, payload)?;
        Some(payload_path)
    } else {
        None
    };

    let record = AutomationRunRecord {
        kind: kind.to_string(),
        status: "ok".into(),
        output_path: output_path.display().to_string(),
        delivery_target: delivery_target.map(str::to_string),
        delivery_payload_path: delivery_payload_path
            .as_ref()
            .map(|path| path.display().to_string()),
        generated_at: Local::now().to_rfc3339(),
    };

    let run_record_path = output_path.with_extension("json");
    std::fs::write(&run_record_path, serde_json::to_string_pretty(&record)?)?;

    if json {
        println!("{}", serde_json::to_string_pretty(&record)?);
    } else {
        eprintln!("Automation run complete: {}", kind);
        eprintln!("  markdown: {}", output_path.display());
        eprintln!("  record: {}", run_record_path.display());
        if let Some(ref payload_path) = delivery_payload_path {
            eprintln!("  delivery payload: {}", payload_path.display());
        }
        println!("{}", serde_json::to_string_pretty(&record)?);
    }

    Ok(())
}

#[derive(Serialize)]
struct PathsReport {
    config_path: PathBuf,
    minutes_dir: PathBuf,
    output_dir: PathBuf,
}

#[derive(Serialize)]
struct MeetingsRootReport {
    schema_version: u32,
    output_dir: PathBuf,
}

fn cmd_meetings_root(json: bool) -> Result<()> {
    let config = Config::load_strict().map_err(anyhow::Error::msg)?;
    let report = MeetingsRootReport {
        schema_version: 1,
        output_dir: config.output_dir,
    };
    if json {
        println!("{}", serde_json::to_string(&report)?);
    } else {
        println!("{}", report.output_dir.display());
    }
    Ok(())
}

fn cmd_paths(json: bool, config: &Config) -> Result<()> {
    if !assistant_policy_allows_restricted_content() {
        anyhow::bail!("local path inventory is unavailable under the active assistant policy");
    }
    let report = PathsReport {
        config_path: Config::config_path(),
        minutes_dir: Config::minutes_dir(),
        output_dir: config.output_dir.clone(),
    };

    if json {
        let envelope = json_envelope("minutes paths", report);
        println!("{}", serde_json::to_string_pretty(&envelope)?);
    } else {
        println!("config_path: {}", report.config_path.display());
        println!("minutes_dir: {}", report.minutes_dir.display());
        println!("output_dir: {}", report.output_dir.display());
    }

    Ok(())
}

#[derive(Serialize)]
struct CleanupReport {
    plan: minutes_core::retention::RetentionPlan,
    applied: bool,
    removed: Vec<PathBuf>,
    errors: Vec<minutes_core::retention::RetentionRemovalError>,
}

fn cmd_storage(json: bool, config: &Config) -> Result<()> {
    if !assistant_policy_allows_restricted_content() {
        anyhow::bail!("storage inventory is unavailable under the active assistant policy");
    }
    let plan = minutes_core::retention::preview_audio_retention(config, Local::now());
    if json {
        let envelope = json_envelope("minutes storage", plan);
        println!("{}", serde_json::to_string_pretty(&envelope)?);
    } else {
        print_storage_summary(&plan, config);
    }
    Ok(())
}

fn cmd_cleanup(apply: bool, older_than: Option<&str>, json: bool, config: &Config) -> Result<()> {
    if !assistant_policy_allows_restricted_content() {
        anyhow::bail!("storage cleanup is unavailable under the active assistant policy");
    }
    let mut effective_config = config.clone();
    if let Some(value) = older_than {
        effective_config.retention.successful_audio_days = parse_retention_days(value)?;
    }

    if apply {
        let moved = minutes_core::retention::retry_failed_audio_handoffs(&effective_config);
        if moved > 0 {
            eprintln!("Moved audio for {moved} earlier recording(s) beside the saved meeting.");
        }
    }
    let plan = minutes_core::retention::preview_audio_retention(&effective_config, Local::now());
    let mut report = CleanupReport {
        plan,
        applied: apply,
        removed: Vec::new(),
        errors: Vec::new(),
    };

    if apply {
        let removal = minutes_core::retention::apply_audio_retention(&report.plan);
        report.removed = removal.removed;
        report.errors = removal.errors;
    }

    if json {
        let envelope = json_envelope("minutes cleanup", report);
        println!("{}", serde_json::to_string_pretty(&envelope)?);
    } else {
        print_cleanup_summary(&report, &effective_config);
    }
    Ok(())
}

fn print_storage_summary(plan: &minutes_core::retention::RetentionPlan, config: &Config) {
    println!("Minutes storage");
    println!("  output_dir: {}", plan.output_dir.display());
    println!(
        "  raw audio: {} across {} file(s)",
        format_bytes(plan.totals.raw_audio_bytes),
        plan.totals.raw_audio_files
    );
    println!(
        "  cleanup candidates: {} across {} file(s)",
        format_bytes(plan.totals.delete_candidate_bytes),
        plan.totals.delete_candidate_files
    );
    println!(
        "  policy: successful audio {}d, failed/needs-review audio {}d, restricted audio {}d, pinned audio kept",
        config.retention.successful_audio_days,
        config.retention.failed_audio_days,
        config.retention.restricted_audio_days
    );
}

fn print_cleanup_summary(report: &CleanupReport, config: &Config) {
    if report.applied {
        println!("Minutes cleanup applied");
        println!("  removed: {} file(s)", report.removed.len());
        if !report.errors.is_empty() {
            println!("  errors: {} file(s)", report.errors.len());
        }
    } else {
        println!("Minutes cleanup preview");
        println!("  no files deleted; pass --apply to remove candidates");
    }
    println!(
        "  candidates: {} across {} file(s)",
        format_bytes(report.plan.totals.delete_candidate_bytes),
        report.plan.totals.delete_candidate_files
    );
    println!(
        "  policy: successful audio {}d, failed/needs-review audio {}d, restricted audio {}d",
        config.retention.successful_audio_days,
        config.retention.failed_audio_days,
        config.retention.restricted_audio_days
    );
}

fn parse_retention_days(value: &str) -> Result<u32> {
    let trimmed = value.trim().to_ascii_lowercase();
    let digits = trimmed
        .strip_suffix("days")
        .or_else(|| trimmed.strip_suffix("day"))
        .or_else(|| trimmed.strip_suffix('d'))
        .unwrap_or(&trimmed)
        .trim();
    let days = digits
        .parse::<u32>()
        .map_err(|_| anyhow::anyhow!("invalid duration '{}'; use values like 14d or 30d", value))?;
    Ok(days)
}

fn format_bytes(bytes: u64) -> String {
    const UNITS: &[&str] = &["B", "KB", "MB", "GB", "TB"];
    let mut value = bytes as f64;
    let mut unit = 0usize;
    while value >= 1024.0 && unit + 1 < UNITS.len() {
        value /= 1024.0;
        unit += 1;
    }
    if unit == 0 {
        format!("{} {}", bytes, UNITS[unit])
    } else {
        format!("{:.1} {}", value, UNITS[unit])
    }
}

fn owner_display(
    who: Option<&str>,
    who_original: Option<&str>,
    who_provenance: Option<&str>,
) -> String {
    let owner = who.unwrap_or("unassigned");
    match (who_original, who_provenance) {
        (Some(original), Some(provenance)) if original != owner => {
            format!("{owner} ({provenance}: {original})")
        }
        _ => owner.to_string(),
    }
}

#[allow(clippy::too_many_arguments)]
/// Resolve `--sync` / `--no-sync` clap flags into a `SyncMode`. Both flags
/// have `conflicts_with` so clap rejects passing both. All modes populate a
/// process-private live-source projection; Force additionally clears it
/// before the scan.
fn resolve_sync_mode(sync: bool, no_sync: bool) -> minutes_core::search::SyncMode {
    if sync {
        minutes_core::search::SyncMode::Force
    } else if no_sync {
        minutes_core::search::SyncMode::Skip
    } else {
        minutes_core::search::SyncMode::Auto
    }
}

/// Record an explicit `--include-restricted` override on the event bus before
/// any results are returned, so the bypass is never silent (consent layer
/// Wave 2). Search text, assignee names, and research questions are themselves
/// potentially sensitive and must not be copied into the durable event log;
/// the MCP boundary keeps its separate privacy-safe scope hash. Best-effort by
/// design: a failed append warns on stderr but never blocks the caller
/// (headless/hook discipline).
fn record_sensitivity_override(surface: &str, _query: Option<&str>) {
    if let Err(error) = minutes_core::events::append_event_strict(
        minutes_core::events::MinutesEvent::SensitivityOverride {
            surface: surface.to_string(),
            query: None,
        },
    ) {
        eprintln!(
            "WARN: could not record sensitivity.override event: {}",
            error
        );
    }
}

/// Whether `minutes setup --model` should save the model as the user's
/// selection: only for an explicit model, without `--download-only`, and never
/// when an assistant surface ran the CLI.
fn setup_selects_model(model_given: bool, download_only: bool, assistant_surface: bool) -> bool {
    model_given && !download_only && !assistant_surface
}

fn restricted_content_policy_allows_override(value: Option<&str>) -> bool {
    !value.is_some_and(|value| value.trim().eq_ignore_ascii_case("deny"))
}

fn assistant_policy_allows_restricted_content() -> bool {
    restricted_content_policy_allows_override(
        std::env::var("MINUTES_CLI_RESTRICTED_POLICY")
            .ok()
            .as_deref(),
    )
}

fn load_cli_config(strict_bridge: bool) -> Result<Config> {
    if strict_bridge {
        Ok(Config::default())
    } else if !assistant_policy_allows_restricted_content() {
        Config::load_strict().map_err(anyhow::Error::msg)
    } else {
        Ok(Config::load())
    }
}

const POLICY_GRAPH_CORPUS_ROOT_ENV: &str = "MINUTES_POLICY_GRAPH_CORPUS_ROOT";

fn apply_agent_policy_graph_corpus(command: &Commands, config: &mut Config) -> Result<()> {
    let root = std::env::var_os(POLICY_GRAPH_CORPUS_ROOT_ENV);
    std::env::remove_var(POLICY_GRAPH_CORPUS_ROOT_ENV);
    let Some(root) = root else {
        return Ok(());
    };
    if assistant_policy_allows_restricted_content()
        || !matches!(
            command,
            Commands::Person { .. } | Commands::People { .. } | Commands::Commitments { .. }
        )
    {
        return Ok(());
    }
    let root = PathBuf::from(root);
    if !root.is_absolute()
        || root.components().any(|component| {
            matches!(
                component,
                std::path::Component::CurDir | std::path::Component::ParentDir
            )
        })
    {
        anyhow::bail!("policy graph corpus root was invalid");
    }
    let canonical = root
        .canonicalize()
        .map_err(|_| anyhow::anyhow!("policy graph corpus root could not be verified"))?;
    if !canonical.is_dir() {
        anyhow::bail!("policy graph corpus root was not a directory");
    }
    config.output_dir = canonical;
    Ok(())
}

/// One descriptor-stable authorization boundary for every CLI command that
/// accepts an exact meeting path. Human CLI sessions retain their historical
/// ability to operate on explicitly restricted meetings; assistant children
/// inheriting `MINUTES_CLI_RESTRICTED_POLICY=deny` are normal-only.
fn read_direct_meeting(
    path: &Path,
    config: &Config,
) -> Result<minutes_core::search::AuthorizedMeetingSnapshot> {
    minutes_core::search::read_authorized_meeting(
        path,
        config,
        assistant_policy_allows_restricted_content(),
    )
    .map_err(|_| anyhow::anyhow!("meeting is unavailable under the active assistant policy"))
}

fn reauthorize_direct_meeting_exact(
    snapshot: &minutes_core::search::AuthorizedMeetingSnapshot,
    config: &Config,
) -> Result<()> {
    snapshot
        .reauthorize_exact(config, assistant_policy_allows_restricted_content())
        .map_err(|_| {
            anyhow::anyhow!(
                "meeting changed or became unavailable under the active assistant policy"
            )
        })
}

fn authorize_restricted_override(requested: bool, surface: &str) -> Result<()> {
    if !requested {
        return Ok(());
    }
    if !assistant_policy_allows_restricted_content() {
        anyhow::bail!(
            "restricted meeting access is unavailable in this assistant session ({surface})"
        );
    }
    record_sensitivity_override(surface, None);
    Ok(())
}

#[allow(clippy::too_many_arguments)]
fn cmd_search(
    query: &str,
    content_type: Option<String>,
    since: Option<String>,
    limit: usize,
    intents_only: bool,
    intent_kind: Option<String>,
    owner: Option<String>,
    format: &str,
    sync_mode: minutes_core::search::SyncMode,
    include_restricted: bool,
    config: &Config,
) -> Result<()> {
    let json_mode = format == "json";
    authorize_restricted_override(include_restricted, "cli.search")?;
    let filters = minutes_core::search::SearchFilters {
        content_type,
        since,
        attendee: None,
        intent_kind: intent_kind.as_deref().map(parse_intent_kind).transpose()?,
        owner,
        recorded_by: None,
        include_restricted,
    };

    if intents_only {
        let results = minutes_core::search::search_intents(query, config, &filters)
            .map_err(|e| anyhow::anyhow!("{}", e))?;
        let limited: Vec<_> = results.into_iter().take(limit).collect();

        if limited.is_empty() {
            if json_mode {
                // In JSON mode, output nothing (empty JSONL)
            } else {
                eprintln!("No intent records found for \"{}\"", query);
                println!("[]");
            }
            return Ok(());
        }

        if json_mode {
            // JSONL: one JSON object per line
            for result in &limited {
                println!("{}", serde_json::to_string(result)?);
            }
        } else {
            for result in &limited {
                let who = owner_display(
                    result.who.as_deref(),
                    result.who_original.as_deref(),
                    result.who_provenance.as_deref(),
                );
                let due = result.by_date.as_deref().unwrap_or("no due date");
                eprintln!(
                    "\n{} — {} [{}]",
                    result.date, result.title, result.content_type
                );
                eprintln!(
                    "  {:?}: {} (@{}, {}, {})",
                    result.kind, result.what, who, result.status, due
                );
                eprintln!("  {}", result.path.display());
            }

            let json = serde_json::to_string_pretty(&limited)?;
            println!("{}", json);
        }
        return Ok(());
    }

    let results = minutes_core::search::search_with_mode(query, config, &filters, sync_mode)?;
    let limited: Vec<_> = results.into_iter().take(limit).collect();

    if limited.is_empty() {
        if json_mode {
            // In JSON mode, output nothing (empty JSONL)
        } else {
            eprintln!("No results found for \"{}\"", query);
            println!("[]");
        }
        return Ok(());
    }

    if json_mode {
        // JSONL: one JSON object per line
        for result in &limited {
            println!("{}", serde_json::to_string(result)?);
        }
    } else {
        for result in &limited {
            eprintln!(
                "\n{} — {} [{}]",
                result.date, result.title, result.content_type
            );
            if !result.snippet.is_empty() {
                eprintln!("  {}", result.snippet);
            }
            eprintln!("  {}", result.path.display());
        }

        // Also output JSON for programmatic use
        let json = serde_json::to_string_pretty(&limited)?;
        println!("{}", json);
    }
    Ok(())
}

fn cmd_actions(assignee: Option<&str>, include_restricted: bool, config: &Config) -> Result<()> {
    authorize_restricted_override(include_restricted, "cli.actions")?;
    let results = minutes_core::search::find_open_actions(config, assignee, include_restricted)
        .map_err(|e| anyhow::anyhow!("{}", e))?;

    if results.is_empty() {
        eprintln!("No open action items found.");
        println!("[]");
        return Ok(());
    }

    eprintln!("Open action items ({}):", results.len());
    for item in &results {
        let due = item.due.as_deref().unwrap_or("no due date");
        eprintln!("  @{}: {} ({})", item.assignee, item.task, due);
        eprintln!("    from: {} — {}", item.meeting_date, item.meeting_title);
    }

    let json = serde_json::to_string_pretty(&results)?;
    println!("{}", json);
    Ok(())
}

fn cmd_list(
    limit: usize,
    content_type: Option<String>,
    sync_mode: minutes_core::search::SyncMode,
    include_restricted: bool,
    config: &Config,
) -> Result<()> {
    // List delegates to search with an empty query — DRY, no duplicated file walking
    cmd_search(
        "",
        content_type,
        None,
        limit,
        false,
        None,
        None,
        "text",
        sync_mode,
        include_restricted,
        config,
    )
}

fn cmd_export(
    content_type: Option<String>,
    output: Option<PathBuf>,
    config: &Config,
) -> Result<()> {
    cmd_export_with_hook(content_type, output, config, |_, _| {})
}

fn cmd_export_with_hook<F>(
    content_type: Option<String>,
    output: Option<PathBuf>,
    config: &Config,
    mut before_row_write: F,
) -> Result<()>
where
    F: FnMut(usize, &minutes_core::search::AuthorizedMeetingSnapshot),
{
    let filters = minutes_core::search::SearchFilters {
        content_type,
        since: None,
        attendee: None,
        intent_kind: None,
        owner: None,
        recorded_by: None,
        include_restricted: assistant_policy_allows_restricted_content(),
    };

    // Reuse search with empty query to get all meetings
    let results = minutes_core::search::search("", config, &filters)?;

    // Bind every row to one descriptor-stable source before opening or
    // truncating the destination. A restricted/malformed member therefore
    // fails the batch without leaving a partially-created export file.
    let authorized = results
        .iter()
        .map(|result| read_direct_meeting(&result.path, config))
        .collect::<Result<Vec<_>>>()?;

    // Build CSV writer (to file or stdout)
    let mut wtr: Box<dyn std::io::Write> = if let Some(ref path) = output {
        Box::new(std::fs::File::create(path)?)
    } else {
        Box::new(std::io::stdout())
    };

    let mut csv_wtr = csv::Writer::from_writer(&mut wtr);
    csv_wtr.write_record(["date", "title", "type", "duration", "path"])?;

    for (index, snapshot) in authorized.iter().enumerate() {
        let frontmatter = &snapshot.frontmatter;
        let content_type = frontmatter.r#type.as_str();
        let date = frontmatter.date.to_rfc3339();
        let path = snapshot.path.display().to_string();
        // This is the final source-policy action before the row sink. Never
        // reopen the ambient pathname for one extra field after authorization.
        before_row_write(index, snapshot);
        reauthorize_direct_meeting_exact(snapshot, config)?;
        csv_wtr.write_record([
            date.as_str(),
            frontmatter.title.as_str(),
            content_type,
            frontmatter.duration.as_str(),
            path.as_str(),
        ])?;
    }

    csv_wtr.flush()?;

    let count = authorized.len();
    if let Some(ref path) = output {
        eprintln!("Exported {} meetings to {}", count, path.display());
    } else {
        eprintln!("Exported {} meetings", count);
    }

    Ok(())
}

#[derive(serde::Serialize)]
struct ConsistencyWithWikiReport {
    #[serde(flatten)]
    consistency: minutes_core::search::ConsistencyReport,
    wiki_provenance: minutes_core::wiki_lint::WikiLintReport,
}

fn format_wiki_provenance_header(wiki: &minutes_core::wiki_lint::WikiLintReport) -> String {
    let mut header = format!(
        "Wiki provenance ({} file(s), {}/{} verified, {} error(s), {} warning(s), {} info):",
        wiki.files_scanned,
        wiki.citations_verified,
        wiki.citations_found,
        wiki.errors,
        wiki.warnings,
        wiki.infos
    );
    if wiki.scan_truncated {
        header.push_str(&format!(
            "\n  Incomplete: a scan limit was reached. Checked against the {} newest meeting(s) \
             ({} wiki file(s) skipped).",
            wiki.meetings_indexed, wiki.files_skipped
        ));
    }
    header
}

fn cmd_consistency(
    owner: Option<&str>,
    stale_after_days: i64,
    wiki_dir: Option<&Path>,
    fail_on_error: bool,
    config: &Config,
) -> Result<()> {
    let report = minutes_core::search::consistency_report(config, owner, stale_after_days)
        .map_err(|e| anyhow::anyhow!("{}", e))?;

    let wiki_report = match wiki_dir {
        Some(dir) => Some(
            minutes_core::wiki_lint::lint_wiki(dir, config, Some(&report))
                .map_err(|e| anyhow::anyhow!("{}", e))?,
        ),
        None => None,
    };

    let has_wiki_findings = wiki_report.as_ref().is_some_and(|w| !w.findings.is_empty());

    if report.decision_conflicts.is_empty()
        && report.stale_commitments.is_empty()
        && !has_wiki_findings
    {
        if let Some(wiki) = &wiki_report {
            eprintln!(
                "No consistency or wiki provenance issues found ({} file(s), {}/{} citation(s) verified).",
                wiki.files_scanned, wiki.citations_verified, wiki.citations_found
            );
            let combined = ConsistencyWithWikiReport {
                consistency: report,
                wiki_provenance: wiki.clone(),
            };
            println!("{}", serde_json::to_string_pretty(&combined)?);
        } else {
            eprintln!("No consistency issues found.");
            println!("{}", serde_json::to_string_pretty(&report)?);
        }
        return Ok(());
    }

    if !report.decision_conflicts.is_empty() {
        eprintln!("Decision conflicts ({}):", report.decision_conflicts.len());
        for conflict in &report.decision_conflicts {
            eprintln!("  topic: {}", conflict.topic);
            eprintln!(
                "  latest: {} — {}",
                conflict.latest.title, conflict.latest.what
            );
            for previous in &conflict.previous {
                eprintln!("  previous: {} — {}", previous.title, previous.what);
            }
            eprintln!("  {}", conflict.latest.path.display());
        }
    }

    if !report.stale_commitments.is_empty() {
        eprintln!("\nStale commitments ({}):", report.stale_commitments.len());
        for stale in &report.stale_commitments {
            let who = owner_display(
                stale.entry.who.as_deref(),
                stale.entry.who_original.as_deref(),
                stale.entry.who_provenance.as_deref(),
            );
            let due = stale.entry.by_date.as_deref().unwrap_or("no due date");
            let reasons = stale.reasons.join(", ");
            eprintln!(
                "  {:?}: {} (@{}, {}, {} days old, {} meetings since)",
                stale.kind, stale.entry.what, who, due, stale.age_days, stale.meetings_since
            );
            eprintln!("    why: {}", reasons);
            if let Some(follow_up) = &stale.latest_follow_up {
                eprintln!(
                    "    latest follow-up: {} — {}",
                    follow_up.date, follow_up.title
                );
            }
            eprintln!("  from: {} — {}", stale.entry.date, stale.entry.title);
            eprintln!("  {}", stale.entry.path.display());
        }
    }

    let wiki_has_errors = wiki_report
        .as_ref()
        .is_some_and(minutes_core::wiki_lint::WikiLintReport::has_errors);

    if let Some(wiki) = wiki_report {
        eprintln!("\n{}", format_wiki_provenance_header(&wiki));
        for finding in &wiki.findings {
            let sev = match finding.severity {
                minutes_core::wiki_lint::WikiLintSeverity::Error => "ERROR",
                minutes_core::wiki_lint::WikiLintSeverity::Warning => "WARN",
                minutes_core::wiki_lint::WikiLintSeverity::Info => "INFO",
            };
            eprintln!(
                "  [{sev}] {}:{} ({:?}) — {}",
                finding.wiki_file.display(),
                finding.line,
                finding.kind,
                finding.detail
            );
            if let Some(rem) = &finding.remediation {
                eprintln!("    fix: {}", rem);
            }
        }
        let has_conflicts = !report.decision_conflicts.is_empty();
        let combined = ConsistencyWithWikiReport {
            consistency: report,
            wiki_provenance: wiki,
        };
        println!("{}", serde_json::to_string_pretty(&combined)?);
        if fail_on_error && (wiki_has_errors || has_conflicts) {
            anyhow::bail!("consistency/wiki provenance check failed (--fail-on-error)");
        }
    } else {
        let has_conflicts = !report.decision_conflicts.is_empty();
        println!("{}", serde_json::to_string_pretty(&report)?);
        if fail_on_error && has_conflicts {
            anyhow::bail!("consistency check found decision conflicts (--fail-on-error)");
        }
    }

    Ok(())
}

fn cmd_person(name: &str, config: &Config) -> Result<()> {
    let profile = match minutes_core::graph_worker::run_policy_projection_worker(
        config,
        minutes_core::graph::PolicyProjectionRequest::PersonProfile {
            selector: name.to_string(),
        },
    )
    .map_err(|error| anyhow::anyhow!(error))?
    {
        minutes_core::graph::PolicyProjectionResponse::PersonProfile(profile) => profile,
        _ => anyhow::bail!("policy graph worker returned the wrong person-profile response"),
    };

    if profile.recent_meetings.is_empty()
        && profile.open_intents.is_empty()
        && profile.recent_decisions.is_empty()
    {
        eprintln!("No profile data found for {}.", name);
        println!("{}", serde_json::to_string_pretty(&profile)?);
        return Ok(());
    }

    eprintln!("Profile for {}:", profile.name);
    if !profile.top_topics.is_empty() {
        eprintln!(
            "  Top topics: {}",
            profile
                .top_topics
                .iter()
                .map(|topic| format!("{} ({})", topic.topic, topic.count))
                .collect::<Vec<_>>()
                .join(", ")
        );
    }
    if !profile.open_intents.is_empty() {
        eprintln!("  Open commitments/actions: {}", profile.open_intents.len());
    }
    if !profile.recent_decisions.is_empty() {
        eprintln!("  Recent decisions: {}", profile.recent_decisions.len());
    }
    if !profile.recent_meetings.is_empty() {
        eprintln!("  Recent meetings:");
        for meeting in &profile.recent_meetings {
            eprintln!("    {} — {}", meeting.date, meeting.title);
        }
    }

    println!("{}", serde_json::to_string_pretty(&profile)?);
    Ok(())
}

fn run_graph_rebuild_worker(config: &Config) -> Result<minutes_core::graph::GraphStats> {
    match minutes_core::graph_worker::run_policy_projection_worker(
        config,
        minutes_core::graph::PolicyProjectionRequest::RebuildStats,
    )
    .map_err(|error| anyhow::anyhow!(error))?
    {
        minutes_core::graph::PolicyProjectionResponse::RebuildStats(stats) => Ok(stats),
        _ => anyhow::bail!("policy graph worker returned the wrong rebuild response"),
    }
}

/// Shell-quote a token for a copy-pasteable command (slugs rarely need it).
fn shell_quote_arg(s: &str) -> String {
    if !s.is_empty()
        && s.chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | '.'))
    {
        s.to_string()
    } else {
        format!("\"{}\"", s.replace('\\', "\\\\").replace('"', "\\\""))
    }
}

/// Render the ready-to-run merge command for a suggested cluster. `slugs[0]` is
/// the highest-evidence spelling (canonical); the rest fold into it.
fn format_merge_command(slugs: &[String]) -> String {
    let quoted: Vec<String> = slugs.iter().map(|s| shell_quote_arg(s)).collect();
    format!("minutes people merge {}", quoted.join(" "))
}

#[derive(Serialize)]
struct PeopleMergeOutput {
    canonical: String,
    aliases: Vec<String>,
    unresolved: Vec<String>,
    saved: bool,
    rebuilt: bool,
    people_before: Option<usize>,
    people_after: Option<usize>,
}

/// Resolve a slug-or-name token to a graph person's display name. Exact match on
/// slug or (case-insensitively) on name; never fuzzy. Returns `(name, resolved)`;
/// an unresolved token is passed through literally so a person not yet in the
/// graph can still be named, but the caller warns about it.
fn resolve_person_token(
    token: &str,
    people: &[minutes_core::graph::PersonSummary],
) -> (String, bool) {
    let t = token.trim();
    if let Some(p) = people.iter().find(|p| p.slug.eq_ignore_ascii_case(t)) {
        return (p.name.clone(), true);
    }
    let name_matches: Vec<&minutes_core::graph::PersonSummary> = people
        .iter()
        .filter(|p| p.name.eq_ignore_ascii_case(t))
        .collect();
    if name_matches.len() == 1 {
        return (name_matches[0].name.clone(), true);
    }
    (t.to_string(), false)
}

fn cmd_people_merge(
    canonical: &str,
    aliases: &[String],
    no_rebuild: bool,
    json: bool,
    config: &Config,
) -> Result<()> {
    use minutes_core::graph;
    use minutes_core::vocabulary;

    // Resolve from the same policy-authorized, process-private projection used
    // by every other graph command. No durable graph cache is trusted here.
    let people = match minutes_core::graph_worker::run_policy_projection_worker(
        config,
        graph::PolicyProjectionRequest::RelationshipMap { limit: 10_000 },
    )
    .map_err(|error| anyhow::anyhow!(error))?
    {
        graph::PolicyProjectionResponse::RelationshipMap(people) => people,
        _ => anyhow::bail!("policy graph worker returned the wrong relationship response"),
    };

    let (canonical_name, canonical_resolved) = resolve_person_token(canonical, &people);
    let mut unresolved: Vec<String> = Vec::new();
    if !canonical_resolved {
        unresolved.push(canonical.trim().to_string());
    }

    // Resolve aliases; drop any that equal the canonical after resolution.
    let mut alias_names: Vec<String> = Vec::new();
    for a in aliases {
        let (name, resolved) = resolve_person_token(a, &people);
        if !resolved {
            unresolved.push(a.trim().to_string());
        }
        if name.eq_ignore_ascii_case(&canonical_name)
            || alias_names.iter().any(|n| n.eq_ignore_ascii_case(&name))
        {
            continue;
        }
        alias_names.push(name);
    }

    if alias_names.is_empty() {
        anyhow::bail!(
            "nothing to merge: no variant distinct from canonical \"{}\"",
            canonical_name
        );
    }

    if !unresolved.is_empty() {
        eprintln!(
            "  Note: not currently in the graph, treated as literal name(s): {}",
            unresolved.join(", ")
        );
    }

    // Persist the confirmed merge as a Person vocabulary entry (canonical +
    // variant aliases). On rebuild the canonicalizer routes every variant to the
    // canonical slug; vocabulary remains durable while graph projections are
    // rebuilt in process-private temporary storage.
    let path = vocabulary::default_path();
    let mut store = vocabulary::load().map_err(|e| anyhow::anyhow!("{}", e))?;
    let now = Local::now().to_rfc3339();
    store.entries.push(vocabulary::VocabularyEntry {
        kind: vocabulary::VocabularyKind::Person,
        canonical: canonical_name.clone(),
        aliases: alias_names.clone(),
        priority: vocabulary::VocabularyPriority::Normal,
        source: vocabulary::VocabularySource::Manual,
        created_at: Some(now.clone()),
        updated_at: Some(now),
        ..vocabulary::VocabularyEntry::default()
    });

    let normalized = match store.normalized() {
        Ok(s) => s,
        Err(e) => {
            // Fail closed on alias conflict; name the offending entry + recovery.
            if let vocabulary::VocabularyError::AliasConflict {
                alias, existing, ..
            } = &e
            {
                let existing_id = vocabulary::load()
                    .ok()
                    .and_then(|s| {
                        s.entries
                            .into_iter()
                            .find(|entry| {
                                entry.kind == vocabulary::VocabularyKind::Person
                                    && entry.canonical.eq_ignore_ascii_case(existing)
                            })
                            .map(|entry| entry.id)
                    })
                    .unwrap_or_default();
                anyhow::bail!(
                    "\"{alias}\" is already a confirmed variant of \"{existing}\"{}. \
                     Merge into \"{existing}\" instead (make it the canonical), or remove that entry first{}.",
                    if existing_id.is_empty() { String::new() } else { format!(" (vocabulary entry {existing_id})") },
                    if existing_id.is_empty() { String::new() } else { format!(": minutes vocabulary remove {existing_id}") }
                );
            }
            return Err(anyhow::anyhow!("{}", e));
        }
    };
    vocabulary::save_at(&path, &normalized).map_err(|e| anyhow::anyhow!("{}", e))?;

    let people_before = Some(people.len());
    let mut rebuilt = false;
    let mut people_after = None;
    if !no_rebuild {
        match run_graph_rebuild_worker(config) {
            Ok(stats) => {
                rebuilt = true;
                people_after = Some(stats.people_count);
            }
            Err(e) => {
                eprintln!(
                    "  Saved the merge, but its live projection could not be verified ({e}). \
                     The correction will be read automatically by future graph commands."
                );
            }
        }
    }

    if json {
        let out = PeopleMergeOutput {
            canonical: canonical_name,
            aliases: alias_names,
            unresolved,
            saved: true,
            rebuilt,
            people_before,
            people_after,
        };
        println!("{}", serde_json::to_string_pretty(&out)?);
    } else {
        eprintln!(
            "Merged {} variant(s) into \"{}\": {}",
            alias_names.len(),
            canonical_name,
            alias_names.join(", ")
        );
        if rebuilt {
            if let (Some(b), Some(a)) = (people_before, people_after) {
                eprintln!("  Correction verified: {b} → {a} people in the current projection.");
            }
        } else if no_rebuild {
            eprintln!(
                "  Saved without validation (--no-rebuild); future graph commands read it automatically."
            );
        }
    }
    Ok(())
}

fn cmd_people(rebuild: bool, json: bool, limit: usize, config: &Config) -> Result<()> {
    use minutes_core::graph;

    let projection = match minutes_core::graph_worker::run_policy_projection_worker(
        config,
        graph::PolicyProjectionRequest::People {
            limit,
            include_commitments: !json,
            include_stats: rebuild,
        },
    )
    .map_err(|error| anyhow::anyhow!(error))?
    {
        graph::PolicyProjectionResponse::People(projection) => projection,
        _ => anyhow::bail!("policy graph worker returned the wrong people response"),
    };

    if let Some(stats) = &projection.stats {
        eprintln!("Verifying relationship projection...");
        eprintln!(
            "Projection verified: {} people, {} meetings, {} commitments in {}ms",
            stats.people_count, stats.meeting_count, stats.commitment_count, stats.rebuild_ms
        );
        if !stats.alias_clusters.is_empty() {
            eprintln!("\nPossible name variants (same person, different spellings?):");
            for cluster in &stats.alias_clusters {
                let shared = if cluster.max_shared_meetings > 0 {
                    format!(" ({} shared meetings)", cluster.max_shared_meetings)
                } else {
                    String::new()
                };
                eprintln!("  {}{}", cluster.members.join(" ↔ "), shared);
                // slugs[0] is the highest-evidence spelling (canonical); the rest
                // fold into it. This is a ready-to-run confirm-merge.
                eprintln!("    merge: {}", format_merge_command(&cluster.slugs));
            }
        }
        if !stats.alias_suggestions.is_empty() {
            eprintln!("\nPossible duplicates (shortened / last-name match):");
            for alias in &stats.alias_suggestions {
                eprintln!(
                    "  {} ↔ {} ({} shared meetings)",
                    alias.name_a, alias.name_b, alias.shared_meetings
                );
            }
        }
        eprintln!();
    }
    let people = projection.people;
    let commitments = projection.commitments;

    if json {
        println!("{}", serde_json::to_string_pretty(&people)?);
        return Ok(());
    }

    if people.is_empty() {
        eprintln!(
            "No relationship contacts found yet. Record a meeting with verified attendees or speakers first."
        );
        return Ok(());
    }

    // Top contacts
    eprintln!("TOP CONTACTS (by relationship score)");
    for person in people.iter().take(limit) {
        let status = if person.losing_touch {
            "\x1b[33m⚠ losing touch\x1b[0m"
        } else if person.open_commitments > 0 {
            &format!(
                "{} open commitment{}",
                person.open_commitments,
                if person.open_commitments != 1 {
                    "s"
                } else {
                    ""
                }
            )
        } else {
            "\x1b[32m✓ all clear\x1b[0m"
        };

        let last = if person.days_since < 1.0 {
            "today".to_string()
        } else if person.days_since < 2.0 {
            "yesterday".to_string()
        } else {
            format!("{}d ago", person.days_since as i64)
        };

        eprintln!(
            "  {:<20} {} meeting{}  last: {:<12} {}",
            person.name,
            person.meeting_count,
            if person.meeting_count != 1 { "s" } else { " " },
            last,
            status
        );
    }

    // Stale commitments
    let stale: Vec<_> = commitments.iter().filter(|c| c.status == "stale").collect();
    if !stale.is_empty() {
        eprintln!("\nSTALE COMMITMENTS");
        for c in &stale {
            let who = c.person_name.as_deref().unwrap_or("unknown");
            eprintln!(
                "  • {} (assigned: {}, due: {})",
                c.text,
                who,
                c.due_date.as_deref().unwrap_or("no date")
            );
        }
    }

    // Losing touch
    let losing: Vec<_> = people.iter().filter(|p| p.losing_touch).collect();
    if !losing.is_empty() {
        eprintln!("\nLOSING TOUCH");
        for person in &losing {
            eprintln!(
                "  {} — {} meetings total, last seen {}d ago",
                person.name, person.meeting_count, person.days_since as i64
            );
        }
    }

    // Print JSON to stdout for programmatic consumption
    println!("{}", serde_json::to_string_pretty(&people)?);
    Ok(())
}

#[derive(Serialize)]
struct VocabularyMutationOutput {
    path: String,
    entries: Vec<minutes_core::vocabulary::VocabularyEntry>,
    note: String,
}

#[derive(Serialize)]
struct VocabularyRemoveOutput {
    path: String,
    removed: bool,
    entries: Vec<minutes_core::vocabulary::VocabularyEntry>,
}

#[derive(Serialize)]
struct VocabularySuggestion {
    canonical: String,
    kind: String,
    aliases: Vec<String>,
    reason: String,
    count: usize,
}

fn cmd_vocabulary(action: VocabularyAction, config: &Config) -> Result<()> {
    match action {
        VocabularyAction::List { json } => cmd_vocabulary_list(json),
        VocabularyAction::Add {
            kind,
            canonical,
            aliases,
            misspellings,
            json,
        } => cmd_vocabulary_add(&kind, &canonical, aliases, misspellings, json),
        VocabularyAction::Remove { id, json } => cmd_vocabulary_remove(&id, json),
        VocabularyAction::Suggest { meeting, json } => {
            cmd_vocabulary_suggest(&meeting, json, config)
        }
        VocabularyAction::Rebuild { json } => cmd_vocabulary_rebuild(json, config),
    }
}

fn cmd_vocabulary_list(json: bool) -> Result<()> {
    let path = minutes_core::vocabulary::default_path();
    let store = minutes_core::vocabulary::load().map_err(|e| anyhow::anyhow!("{}", e))?;
    if json {
        println!("{}", serde_json::to_string_pretty(&store)?);
        return Ok(());
    }

    if store.entries.is_empty() {
        eprintln!("No vocabulary entries yet.");
        eprintln!(
            "Add one with: minutes vocabulary add --kind person \"Elijah Potter\" --alias Elijah"
        );
        eprintln!("Vocabulary file: {}", path.display());
        return Ok(());
    }

    eprintln!("Vocabulary entries ({}):", store.entries.len());
    for entry in &store.entries {
        let aliases = if entry.aliases.is_empty() {
            String::new()
        } else {
            format!(" aliases: {}", entry.aliases.join(", "))
        };
        eprintln!(
            "  {} [{}] {}{}",
            entry.id,
            vocabulary_kind_label(entry.kind),
            entry.canonical,
            aliases
        );
    }
    eprintln!("Vocabulary file: {}", path.display());
    Ok(())
}

fn cmd_vocabulary_add(
    kind: &str,
    canonical: &str,
    aliases: Vec<String>,
    misspellings: Vec<String>,
    json: bool,
) -> Result<()> {
    let path = minutes_core::vocabulary::default_path();
    let mut store = minutes_core::vocabulary::load().map_err(|e| anyhow::anyhow!("{}", e))?;
    let now = Local::now().to_rfc3339();
    store
        .entries
        .push(minutes_core::vocabulary::VocabularyEntry {
            kind: parse_vocabulary_kind(kind)?,
            canonical: canonical.to_string(),
            aliases,
            misspellings,
            priority: minutes_core::vocabulary::VocabularyPriority::Normal,
            source: minutes_core::vocabulary::VocabularySource::Manual,
            created_at: Some(now.clone()),
            updated_at: Some(now),
            ..minutes_core::vocabulary::VocabularyEntry::default()
        });
    let store = store.normalized().map_err(|e| anyhow::anyhow!("{}", e))?;
    minutes_core::vocabulary::save_at(&path, &store).map_err(|e| anyhow::anyhow!("{}", e))?;

    let output = VocabularyMutationOutput {
        path: path.display().to_string(),
        entries: store.entries,
        note: "Saved. Future transcripts, search, and live graph answers can use this vocabulary; existing raw transcripts stay unchanged.".into(),
    };
    if json {
        println!("{}", serde_json::to_string_pretty(&output)?);
    } else {
        eprintln!("Saved vocabulary entry for \"{}\".", canonical.trim());
        eprintln!("Future transcripts, search, and live graph answers can use it.");
        eprintln!("Existing raw transcripts stay unchanged.");
    }
    Ok(())
}

fn cmd_vocabulary_remove(id: &str, json: bool) -> Result<()> {
    let path = minutes_core::vocabulary::default_path();
    let mut store = minutes_core::vocabulary::load().map_err(|e| anyhow::anyhow!("{}", e))?;
    let before = store.entries.len();
    // Match by id or by exact canonical, so non-Latin-script entries (whose id
    // is a `<kind>-<hash>` derived from an empty ASCII slug) can be removed by
    // the canonical the user typed, not just an opaque hash id. (#511)
    store
        .entries
        .retain(|entry| entry.id != id && entry.canonical != id);
    let removed = store.entries.len() != before;
    let store = store.normalized().map_err(|e| anyhow::anyhow!("{}", e))?;
    minutes_core::vocabulary::save_at(&path, &store).map_err(|e| anyhow::anyhow!("{}", e))?;

    let output = VocabularyRemoveOutput {
        path: path.display().to_string(),
        removed,
        entries: store.entries,
    };
    if json {
        println!("{}", serde_json::to_string_pretty(&output)?);
    } else if removed {
        eprintln!("Removed vocabulary entry: {}", id);
        eprintln!("Existing raw transcripts stay unchanged.");
    } else {
        eprintln!("No vocabulary entry found with id or canonical: {}", id);
    }
    Ok(())
}

fn cmd_vocabulary_suggest(meeting: &Path, json: bool, config: &Config) -> Result<()> {
    let authorized = read_direct_meeting(meeting, config)?;
    let meeting = &authorized.path;
    let content = &authorized.content;
    let (frontmatter, body) = minutes_core::markdown::split_frontmatter(content);
    let store = minutes_core::vocabulary::load().unwrap_or_default();
    let suggestions = vocabulary_suggestions_from_meeting(frontmatter, body, &store);
    reauthorize_direct_meeting_exact(&authorized, config)?;

    if json {
        println!("{}", serde_json::to_string_pretty(&suggestions)?);
        return Ok(());
    }

    if suggestions.is_empty() {
        eprintln!("No vocabulary suggestions found for {}.", meeting.display());
        return Ok(());
    }

    eprintln!("Vocabulary suggestions for {}:", meeting.display());
    for suggestion in &suggestions {
        eprintln!(
            "  {} [{}] — {} (count: {})",
            suggestion.canonical, suggestion.kind, suggestion.reason, suggestion.count
        );
    }
    eprintln!("Suggestions are not applied automatically. Add one with:");
    eprintln!("  minutes vocabulary add --kind person \"Name\" --alias Alias");
    Ok(())
}

fn cmd_vocabulary_rebuild(json: bool, config: &Config) -> Result<()> {
    let stats = run_graph_rebuild_worker(config)?;
    if json {
        println!("{}", serde_json::to_string_pretty(&stats)?);
    } else {
        eprintln!(
            "Verified vocabulary against a live graph projection: {} people, {} meetings, {} commitments in {}ms",
            stats.people_count, stats.meeting_count, stats.commitment_count, stats.rebuild_ms
        );
        eprintln!("Existing raw transcripts stay unchanged.");
    }
    Ok(())
}

fn vocabulary_suggestions_from_meeting(
    frontmatter: &str,
    body: &str,
    store: &minutes_core::vocabulary::VocabularyStore,
) -> Vec<VocabularySuggestion> {
    let mut known = std::collections::HashSet::new();
    for entry in &store.entries {
        for form in entry.surface_forms() {
            known.insert(vocabulary_key(&form));
        }
    }

    let mut suggestions = Vec::new();
    if let Ok(frontmatter) =
        serde_yaml::from_str::<minutes_core::markdown::Frontmatter>(frontmatter)
    {
        for attendee in frontmatter.normalized_attendees() {
            let canonical = clean_vocabulary_attendee_suggestion(&attendee);
            if canonical.is_empty() || !known.insert(vocabulary_key(&canonical)) {
                continue;
            }
            suggestions.push(VocabularySuggestion {
                canonical: canonical.clone(),
                kind: "person".into(),
                aliases: vec![],
                reason: "attendee not in vocabulary".into(),
                count: 1,
            });
            for token in canonical.split_whitespace() {
                known.insert(vocabulary_key(token));
            }
        }
    }

    let mut counts: std::collections::HashMap<String, usize> = std::collections::HashMap::new();
    for phrase in proper_noun_phrases(body) {
        if known.contains(&vocabulary_key(&phrase)) {
            continue;
        }
        *counts.entry(phrase).or_default() += 1;
    }

    let mut repeated = counts
        .into_iter()
        .filter(|(phrase, count)| *count >= 2 && phrase.len() >= 4)
        .collect::<Vec<_>>();
    repeated.sort_by(|a, b| b.1.cmp(&a.1).then_with(|| a.0.cmp(&b.0)));

    for (phrase, count) in repeated.into_iter().take(10) {
        suggestions.push(VocabularySuggestion {
            canonical: phrase,
            kind: "term".into(),
            aliases: vec![],
            reason: "repeated capitalized phrase in transcript".into(),
            count,
        });
    }

    suggestions.truncate(20);
    suggestions
}

fn proper_noun_phrases(body: &str) -> Vec<String> {
    let mut phrases = Vec::new();

    for line in body.lines() {
        let trimmed = line.trim();
        if trimmed.is_empty()
            || trimmed.starts_with('#')
            || trimmed.starts_with("- ")
            || trimmed.starts_with("* ")
        {
            continue;
        }

        for sentence in trimmed.split(['.', '!', '?', ';', ':']) {
            let mut current = Vec::new();
            for (index, token) in sentence.split_whitespace().enumerate() {
                let cleaned = token.trim_matches(|c: char| !c.is_alphanumeric());
                let looks_like_nameish = cleaned.len() >= 2
                    && cleaned.chars().next().is_some_and(|ch| ch.is_uppercase())
                    && !cleaned.chars().all(|ch| ch.is_uppercase())
                    && !is_vocabulary_noise_token(cleaned)
                    && !is_vocabulary_sentence_starter(cleaned, index);

                if looks_like_nameish {
                    current.push(cleaned.to_string());
                    continue;
                }

                if !current.is_empty() {
                    phrases.push(current.join(" "));
                    current.clear();
                }
            }
            if !current.is_empty() {
                phrases.push(current.join(" "));
            }
        }
    }
    phrases
}

fn clean_vocabulary_attendee_suggestion(value: &str) -> String {
    let without_parenthetical = value
        .split_once(" (")
        .map(|(name, _)| name)
        .unwrap_or(value)
        .trim();
    without_parenthetical
        .trim_matches(|c: char| c == '-' || c == ',' || c == ';')
        .trim()
        .to_string()
}

fn is_vocabulary_noise_token(token: &str) -> bool {
    token.starts_with("SPEAKER_")
        || matches!(
            token,
            "Actually"
                | "Absolutely"
                | "Awesome"
                | "Basically"
                | "Because"
                | "Cool"
                | "Does"
                | "Exactly"
                | "Friday"
                | "Good"
                | "Great"
                | "Have"
                | "Hello"
                | "He's"
                | "Hey"
                | "I"
                | "I'll"
                | "I'm"
                | "I've"
                | "It's"
                | "Let's"
                | "Like"
                | "Make"
                | "Monday"
                | "No"
                | "Okay"
                | "Right"
                | "Saturday"
                | "She's"
                | "Sunday"
                | "Sure"
                | "They"
                | "Thanks"
                | "Thank"
                | "That"
                | "That's"
                | "There"
                | "There's"
                | "Then"
                | "Thursday"
                | "Tuesday"
                | "This"
                | "Totally"
                | "Wednesday"
                | "Well"
                | "We're"
                | "What"
                | "Why"
                | "Your"
                | "Yeah"
                | "Yep"
                | "You're"
        )
}

fn is_vocabulary_sentence_starter(token: &str, index: usize) -> bool {
    index == 0
        && matches!(
            token,
            "A" | "An"
                | "And"
                | "But"
                | "I"
                | "It"
                | "Later"
                | "Meeting"
                | "Next"
                | "So"
                | "That"
                | "The"
                | "Then"
                | "These"
                | "This"
                | "Today"
                | "Tomorrow"
                | "Transcript"
                | "We"
                | "Yesterday"
        )
}

fn parse_vocabulary_kind(kind: &str) -> Result<minutes_core::vocabulary::VocabularyKind> {
    match kind {
        "person" => Ok(minutes_core::vocabulary::VocabularyKind::Person),
        "organization" => Ok(minutes_core::vocabulary::VocabularyKind::Organization),
        "project" => Ok(minutes_core::vocabulary::VocabularyKind::Project),
        "term" => Ok(minutes_core::vocabulary::VocabularyKind::Term),
        "acronym" => Ok(minutes_core::vocabulary::VocabularyKind::Acronym),
        other => Err(anyhow::anyhow!("unknown vocabulary kind: {}", other)),
    }
}

fn vocabulary_kind_label(kind: minutes_core::vocabulary::VocabularyKind) -> &'static str {
    match kind {
        minutes_core::vocabulary::VocabularyKind::Person => "person",
        minutes_core::vocabulary::VocabularyKind::Organization => "organization",
        minutes_core::vocabulary::VocabularyKind::Project => "project",
        minutes_core::vocabulary::VocabularyKind::Term => "term",
        minutes_core::vocabulary::VocabularyKind::Acronym => "acronym",
    }
}

fn vocabulary_key(value: &str) -> String {
    value
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ")
        .trim()
        .to_ascii_lowercase()
}

fn cmd_commitments(person: Option<&str>, json: bool, limit: usize, config: &Config) -> Result<()> {
    use minutes_core::graph;

    let commitments = match minutes_core::graph_worker::run_policy_projection_worker(
        config,
        graph::PolicyProjectionRequest::Commitments {
            selector: person.map(str::to_string),
            limit,
        },
    )
    .map_err(|error| anyhow::anyhow!(error))?
    {
        graph::PolicyProjectionResponse::Commitments(commitments) => commitments,
        _ => anyhow::bail!("policy graph worker returned the wrong commitment response"),
    };

    if json {
        println!("{}", serde_json::to_string_pretty(&commitments)?);
        return Ok(());
    }

    if commitments.is_empty() {
        let scope = person.map(|p| format!(" for {}", p)).unwrap_or_default();
        eprintln!("No open commitments found{}.", scope);
        return Ok(());
    }

    // Group by status for clear output
    let stale: Vec<_> = commitments.iter().filter(|c| c.status == "stale").collect();
    let open: Vec<_> = commitments.iter().filter(|c| c.status == "open").collect();

    if !stale.is_empty() {
        eprintln!("STALE ({} overdue)", stale.len());
        for c in &stale {
            let who = c.person_name.as_deref().unwrap_or("unassigned");
            eprintln!(
                "  \x1b[33m⚠\x1b[0m {} \x1b[2m({}; due: {}; from: {})\x1b[0m",
                c.text,
                who,
                c.due_date.as_deref().unwrap_or("no date"),
                c.meeting_title,
            );
        }
    }

    if !open.is_empty() {
        if !stale.is_empty() {
            eprintln!();
        }
        eprintln!("OPEN ({})", open.len());
        for c in &open {
            let who = c.person_name.as_deref().unwrap_or("unassigned");
            eprintln!(
                "  · {} \x1b[2m({}; from: {})\x1b[0m",
                c.text, who, c.meeting_title
            );
        }
    }

    Ok(())
}

fn cmd_research(
    query: &str,
    content_type: Option<String>,
    since: Option<String>,
    attendee: Option<String>,
    include_restricted: bool,
    config: &Config,
) -> Result<()> {
    authorize_restricted_override(include_restricted, "cli.research")?;
    let filters = minutes_core::search::SearchFilters {
        content_type,
        since,
        attendee,
        intent_kind: None,
        owner: None,
        recorded_by: None,
        include_restricted,
    };

    let report = minutes_core::search::cross_meeting_research(query, config, &filters)
        .map_err(|e| anyhow::anyhow!("{}", e))?;

    if report.related_decisions.is_empty()
        && report.related_open_intents.is_empty()
        && report.recent_meetings.is_empty()
    {
        eprintln!("No cross-meeting results found for {}.", query);
        println!("{}", serde_json::to_string_pretty(&report)?);
        return Ok(());
    }

    eprintln!("Cross-meeting research for {}:", query);
    if !report.related_topics.is_empty() {
        eprintln!(
            "  Related topics: {}",
            report
                .related_topics
                .iter()
                .map(|topic| format!("{} ({})", topic.topic, topic.count))
                .collect::<Vec<_>>()
                .join(", ")
        );
    }
    if !report.related_decisions.is_empty() {
        eprintln!("  Recent decisions:");
        for decision in &report.related_decisions {
            eprintln!("    {} — {}", decision.date, decision.what);
        }
    }
    if !report.related_open_intents.is_empty() {
        eprintln!("  Open follow-ups:");
        for intent in &report.related_open_intents {
            let owner = owner_display(
                intent.who.as_deref(),
                intent.who_original.as_deref(),
                intent.who_provenance.as_deref(),
            );
            let due = intent.by_date.as_deref().unwrap_or("no due date");
            eprintln!(
                "    {:?}: {} (@{}, {})",
                intent.kind, intent.what, owner, due
            );
        }
    }
    if !report.recent_meetings.is_empty() {
        eprintln!("  Matching meetings:");
        for meeting in &report.recent_meetings {
            eprintln!("    {} — {}", meeting.date, meeting.title);
        }
    }

    println!("{}", serde_json::to_string_pretty(&report)?);
    Ok(())
}

fn parse_intent_kind(kind: &str) -> Result<minutes_core::markdown::IntentKind> {
    match kind {
        "action-item" => Ok(minutes_core::markdown::IntentKind::ActionItem),
        "decision" => Ok(minutes_core::markdown::IntentKind::Decision),
        "open-question" => Ok(minutes_core::markdown::IntentKind::OpenQuestion),
        "commitment" => Ok(minutes_core::markdown::IntentKind::Commitment),
        other => anyhow::bail!(
            "unknown intent kind: {}. Use action-item, decision, open-question, or commitment.",
            other
        ),
    }
}

fn knowledge_ingest_failure_message(
    source_scope: &str,
    error: &(dyn std::error::Error + 'static),
) -> String {
    let reason = if error.to_string().contains("restricted") {
        "restricted"
    } else {
        "unreadable, malformed, or outside the configured corpus"
    };
    let cleanup = if minutes_core::knowledge::knowledge_failure_cleanup_confirmed(error) {
        "derivatives retracted"
    } else {
        "derivative cleanup/revalidation was not confirmed"
    };
    format!("  SKIP {}: {} ({})", source_scope, reason, cleanup)
}

fn cmd_ingest(path: Option<PathBuf>, all: bool, dry_run: bool, config: &Config) -> Result<()> {
    if !config.knowledge.enabled || config.knowledge.path.as_os_str().is_empty() {
        eprintln!("Knowledge base is not configured.");
        eprintln!("Add this to ~/.config/minutes/config.toml:\n");
        eprintln!("[knowledge]");
        eprintln!("enabled = true");
        eprintln!("path = \"/path/to/your/knowledge/base\"");
        eprintln!("adapter = \"wiki\"  # or \"para\", \"obsidian\"");
        return Ok(());
    }

    let files: Vec<PathBuf> = if all {
        let mut found = minutes_core::knowledge::live_corpus_markdown_paths(config);
        found.retain(|path| !path.starts_with(config.output_dir.join("memos")));
        found.sort();
        if !dry_run {
            let reconciled = minutes_core::knowledge::reconcile_knowledge_derivatives(config)
                .map_err(|error| anyhow::anyhow!(error.to_string()))?;
            if reconciled.facts_removed > 0 || reconciled.log_entries_removed > 0 {
                eprintln!(
                    "  retracted {} stale fact(s) and {} stale log entry/entries whose sources are no longer policy-authorized",
                    reconciled.facts_removed, reconciled.log_entries_removed
                );
            }
        }
        found
    } else if let Some(ref p) = path {
        if p.exists() && std::fs::symlink_metadata(p)?.file_type().is_symlink() {
            eprintln!(
                "meeting source {} is policy-ineligible; any tracked derivatives will be retracted",
                minutes_core::knowledge::privacy_safe_source_scope(p)
            );
        }
        vec![p.clone()]
    } else {
        eprintln!("Usage: minutes ingest <path> or minutes ingest --all");
        return Ok(());
    };

    eprintln!(
        "Ingesting {} meeting(s) into knowledge base at {}",
        files.len(),
        config.knowledge.path.display()
    );
    if dry_run {
        eprintln!("(dry run — no files will be written)\n");
    }

    let mut total_written = 0usize;
    let mut total_skipped = 0usize;
    let mut total_people = std::collections::HashSet::new();
    let mut errors = 0usize;

    for file in &files {
        let source_scope = minutes_core::knowledge::privacy_safe_source_scope(file);

        if dry_run {
            let facts = match minutes_core::knowledge::preview_ingest_file(file, config) {
                Ok(facts) => facts,
                Err(_) => {
                    eprintln!("  SKIP {}: policy-ineligible source", source_scope);
                    errors += 1;
                    continue;
                }
            };
            let fact_count: usize = facts.iter().map(|pf| pf.facts.len()).sum();
            let people: Vec<&str> = facts.iter().map(|pf| pf.name.as_str()).collect();
            if fact_count > 0 {
                eprintln!(
                    "  {} — {} fact(s) for: {}",
                    source_scope,
                    fact_count,
                    people.join(", ")
                );
            }
            total_written += fact_count;
        } else {
            match minutes_core::knowledge::ingest_file(file, config) {
                Ok(result) => {
                    if result.facts_written > 0 {
                        eprintln!(
                            "  {} — {} written, {} skipped — {}",
                            source_scope,
                            result.facts_written,
                            result.facts_skipped,
                            result.people_updated.join(", ")
                        );
                    }
                    total_written += result.facts_written;
                    total_skipped += result.facts_skipped;
                    for p in result.people_updated {
                        total_people.insert(p);
                    }
                }
                Err(error) => {
                    eprintln!(
                        "{}",
                        knowledge_ingest_failure_message(&source_scope, error.as_ref())
                    );
                    errors += 1;
                }
            }
        }
    }

    eprintln!(
        "\nDone. {} fact(s) written, {} skipped, {} error(s), {} people updated.",
        total_written,
        total_skipped,
        errors,
        total_people.len()
    );

    Ok(())
}

fn cmd_agent_readiness(
    json: bool,
    readiness: &minutes_core::knowledge::AgentTrustReadiness,
) -> Result<()> {
    if json {
        println!("{}", serde_json::to_string(&readiness)?);
    } else if readiness.ready {
        println!("Agent readiness: ready ({:?})", readiness.qmd_retirement);
    } else {
        println!("Agent readiness: blocked");
        println!(
            "{}",
            readiness
                .remediation
                .as_deref()
                .unwrap_or(minutes_core::knowledge::AGENT_TRUST_READINESS_REMEDIATION)
        );
    }
    Ok(())
}

fn cmd_knowledge_status(json: bool) -> Result<()> {
    // Do not use main's compatibility `Config::load()` value here. This is a
    // trust boundary: an existing unreadable/malformed policy must never be
    // interpreted as disabled/default configuration.
    let config = Config::load_strict().map_err(anyhow::Error::msg)?;
    let status = minutes_core::knowledge::knowledge_status_snapshot(&config)
        .map_err(|_| anyhow::anyhow!("Persistent meeting derivatives could not be safely read."))?;
    if json {
        println!("{}", serde_json::to_string(&status)?);
    } else if status.enabled && status.configured {
        println!(
            "Knowledge base enabled ({} profiles, {} log entries).",
            status.people_count, status.log_entries
        );
    } else {
        println!("Knowledge base not configured or disabled.");
    }
    Ok(())
}

/// Resolve a single meeting `.md` file from a path or search term.
///
/// Both branches canonicalize the result and require it to live under the
/// meetings directory, so neither a crafted path nor a symlinked search hit can
/// point a mutating command at a file outside the user's meetings.
fn resolve_single_meeting(meeting: &str, config: &Config) -> Result<std::path::PathBuf> {
    // Restrict the search to meetings so a memo/dictation never resolves here.
    resolve_artifact_path(meeting, config, Some("meeting"), "meeting")
}

/// Resolve an artifact path from a direct path or a search term while ensuring
/// the result remains contained by the configured meetings directory.
fn resolve_artifact_path(
    query: &str,
    config: &Config,
    content_type: Option<&str>,
    kind_desc: &str,
) -> Result<std::path::PathBuf> {
    let meetings_dir = &config.output_dir;
    let meetings_canonical = meetings_dir
        .canonicalize()
        .unwrap_or_else(|_| meetings_dir.clone());
    let ensure_contained = |canonical: std::path::PathBuf| -> Result<std::path::PathBuf> {
        if !canonical.starts_with(&meetings_canonical) {
            anyhow::bail!(
                "path {} is outside the meetings directory ({})",
                canonical.display(),
                meetings_dir.display()
            );
        }
        Ok(canonical)
    };

    let path = std::path::PathBuf::from(query);
    if path.exists() {
        return ensure_contained(path.canonicalize()?);
    }

    let filters = minutes_core::search::SearchFilters {
        content_type: content_type.map(Into::into),
        since: None,
        attendee: None,
        intent_kind: None,
        owner: None,
        recorded_by: None,
        include_restricted: assistant_policy_allows_restricted_content(),
    };
    let results = minutes_core::search::search(query, config, &filters)?;
    if results.is_empty() {
        anyhow::bail!("no {kind_desc} found matching: {query}");
    }
    ensure_contained(results[0].path.canonicalize()?)
}

/// Extract the body of the `## Transcript` section. Scans line-by-line so a
/// fenced code block or a heading like `## Transcript cleanup notes` cannot be
/// mistaken for the real transcript: only an H2 whose text is exactly
/// `Transcript` (outside any code fence) opens the section, and the next real H2
/// closes it. Returns `None` when there is no such section.
fn transcript_section(body: &str) -> Option<String> {
    // Read-only extraction, so the lenient first-match variant is correct;
    // writers (resummarize) go through find_unique_section and fail closed.
    minutes_core::markdown::first_section_text(body, "Transcript")
}

/// Merge a freshly-computed speaker map into the existing one without ever
/// downgrading an existing High-confidence attribution. Fresh entries (Medium at
/// most, from the LLM) fill in or refresh anything not already High-confidence.
fn merge_speaker_map(
    existing: &[minutes_core::diarize::SpeakerAttribution],
    fresh: &[minutes_core::diarize::SpeakerAttribution],
) -> Vec<minutes_core::diarize::SpeakerAttribution> {
    use minutes_core::diarize::Confidence;
    use std::collections::BTreeMap;

    fn rank(c: Confidence) -> u8 {
        match c {
            Confidence::High => 2,
            Confidence::Medium => 1,
            Confidence::Low => 0,
        }
    }

    let mut by_label: BTreeMap<String, minutes_core::diarize::SpeakerAttribution> = BTreeMap::new();
    // Fold existing entries, keeping the highest-confidence one per label. This
    // guards against a malformed frontmatter that lists the same label twice
    // (e.g. High then Medium) silently dropping the High before merge.
    for a in existing {
        match by_label.get(&a.speaker_label) {
            Some(cur) if rank(cur.confidence) >= rank(a.confidence) => {}
            _ => {
                by_label.insert(a.speaker_label.clone(), a.clone());
            }
        }
    }
    // Apply fresh results only where the retained existing entry is not High.
    for a in fresh {
        match by_label.get(&a.speaker_label) {
            Some(cur) if cur.confidence == Confidence::High => {} // never downgrade
            _ => {
                by_label.insert(a.speaker_label.clone(), a.clone());
            }
        }
    }
    by_label.into_values().collect()
}

/// Re-run Level-1 speaker mapping on an existing meeting and (with `--apply`)
/// write the merged map plus a `speaker_mapping` health block. Recovery path for
/// meetings whose mapping failed, timed out, or never ran.
fn cmd_redo_speaker_mapping(
    meeting: &str,
    apply: bool,
    engine: Option<String>,
    json: bool,
    config: &Config,
) -> Result<()> {
    if apply && !assistant_policy_allows_restricted_content() {
        anyhow::bail!("speaker-map mutation is unavailable under the active assistant policy");
    }
    let resolved = resolve_single_meeting(meeting, config)?;
    let authorized = read_direct_meeting(&resolved, config)?;
    let path = authorized.path.clone();
    let (_, body) = minutes_core::markdown::split_frontmatter(&authorized.content);
    let fm = authorized.frontmatter.clone();

    // Only meetings carry diarized speaker labels. Refuse memos/dictation so we
    // never write a speaker map (or call the LLM) on a non-meeting file.
    if fm.r#type != minutes_core::markdown::ContentType::Meeting {
        anyhow::bail!(
            "{} is type {:?}, not a meeting; redo-speaker-mapping only operates on meetings",
            path.display(),
            fm.r#type
        );
    }

    // Source-of-truth contract: we map the diarized transcript against the
    // recorded attendee pool. If either is missing there is nothing to do, and
    // we say exactly which side is missing rather than silently producing junk.
    let transcript = transcript_section(body);
    let labels: Vec<String> = transcript
        .as_deref()
        .map(minutes_core::summarize::extract_speaker_labels_pub)
        .unwrap_or_default();
    let attendees = fm.normalized_attendees();

    // Engine override (validated lazily by the summarizer).
    let mut cfg = config.clone();
    if let Some(e) = &engine {
        cfg.summarization.engine = e.clone();
    }
    let model = minutes_core::summarize::speaker_mapping_model_hint(&cfg);

    // Contract failures short-circuit to a `skipped` health block.
    let skip_reason: Option<&str> = if transcript.is_none() {
        Some("no ## Transcript section in this meeting")
    } else if labels.is_empty() {
        Some("no anonymous SPEAKER_n labels remain to remap")
    } else if attendees.is_empty() {
        Some("no attendees recorded to map against; add attendees: to the frontmatter and retry")
    } else {
        None
    };

    if let Some(reason) = skip_reason {
        let health = minutes_core::markdown::SpeakerMappingHealth {
            status: "skipped".into(),
            model,
            diarized_speakers: labels.len(),
            mapped_speakers: 0,
            attendees: attendees.len(),
            duration_ms: None,
            reason: Some(reason.to_string()),
            last_run: Some(Local::now().to_rfc3339()),
        };
        reauthorize_direct_meeting_exact(&authorized, config)?;
        report_redo_result(
            &path,
            apply,
            json,
            &fm.speaker_map,
            &fm.speaker_map,
            &health,
            config,
        )?;
        return Ok(());
    }

    let transcript = transcript.expect("transcript present past contract check");
    let started = std::time::Instant::now();
    let fresh = minutes_core::summarize::map_speakers_with_pre_egress(
        &transcript,
        &attendees,
        &cfg,
        None,
        || reauthorize_direct_meeting_exact(&authorized, config).map_err(|error| error.to_string()),
    )
    .map_err(anyhow::Error::msg)?;
    let duration_ms = started.elapsed().as_millis() as u64;
    let merged = merge_speaker_map(&fm.speaker_map, &fresh);

    let health = minutes_core::markdown::SpeakerMappingHealth {
        status: if fresh.is_empty() {
            "empty".into()
        } else {
            "ok".into()
        },
        model,
        diarized_speakers: labels.len(),
        mapped_speakers: fresh.len(),
        attendees: attendees.len(),
        duration_ms: Some(duration_ms),
        reason: if fresh.is_empty() {
            Some("mapper ran but produced no confident matches".into())
        } else {
            None
        },
        last_run: Some(Local::now().to_rfc3339()),
    };

    // A source that changes while the provider is answering invalidates both
    // the returned names and any health/frontmatter write.
    reauthorize_direct_meeting_exact(&authorized, config)?;
    report_redo_result(
        &path,
        apply,
        json,
        &fm.speaker_map,
        &merged,
        &health,
        config,
    )?;
    Ok(())
}

/// Apply (when `--apply`) then render the outcome of a redo run.
///
/// The write happens BEFORE any output so a failed write returns an error
/// instead of first printing a success line/JSON the caller would trust. On
/// `--apply` the `speaker_mapping` health block is always recorded (so a re-run
/// is visible in the frontmatter) even when the map itself did not change.
fn report_redo_result(
    path: &std::path::Path,
    apply: bool,
    json: bool,
    before: &[minutes_core::diarize::SpeakerAttribution],
    after: &[minutes_core::diarize::SpeakerAttribution],
    health: &minutes_core::markdown::SpeakerMappingHealth,
    _config: &Config,
) -> Result<()> {
    let map_changed = before != after;
    let mut frontmatter_written = false;

    // Write first: if this fails we propagate the error and emit no success output.
    if apply {
        let health_owned = health.clone();
        if map_changed {
            let after_owned = after.to_vec();
            minutes_core::markdown::update_frontmatter(path, move |f| {
                f.speaker_map = after_owned;
                f.speaker_mapping = Some(health_owned);
            })?;
        } else {
            minutes_core::markdown::update_frontmatter(path, move |f| {
                f.speaker_mapping = Some(health_owned);
            })?;
        }
        frontmatter_written = true;
    }

    if json {
        let payload = serde_json::json!({
            "path": path.display().to_string(),
            "map_changed": map_changed,
            "written": frontmatter_written,
            "health": health,
            "speaker_map": after,
        });
        println!(
            "{}",
            serde_json::to_string_pretty(&json_envelope("redo-speaker-mapping", payload))?
        );
        return Ok(());
    }

    println!("Meeting: {}", path.display());
    println!(
        "  status: {} ({} of {} labels named, {} attendees)",
        health.status, health.mapped_speakers, health.diarized_speakers, health.attendees
    );
    if let Some(reason) = &health.reason {
        println!("  reason: {reason}");
    }
    if after.is_empty() {
        println!("  map: (none)");
    } else {
        for a in after {
            println!(
                "  map: {} -> {} [{:?}, {:?}]",
                a.speaker_label, a.name, a.confidence, a.source
            );
        }
    }
    if frontmatter_written {
        if map_changed {
            println!("  written: speaker_map + speaker_mapping health updated");
        } else {
            println!("  written: speaker_mapping health updated (map unchanged)");
        }
    } else {
        println!("  (dry run: re-run with --apply to write)");
    }

    Ok(())
}

/// Resolve a meeting **or memo** `.md` file from a path or search term.
///
/// `resummarize` accepts more content types than `redo-speaker-mapping`
/// (memos and `source: text-import` files get summaries too), so this
/// resolver searches without a content-type filter and lets the core
/// validation reject unsupported artifacts (dictation, no-speech,
/// `capture: none`) with a precise error. Same containment guarantee as
/// [`resolve_single_meeting`]: results must live under the meetings dir.
fn resolve_single_artifact(meeting: &str, config: &Config) -> Result<std::path::PathBuf> {
    resolve_artifact_path(meeting, config, None, "meeting or memo")
}

fn describe_merge_disposition(d: &minutes_core::resummarize::MergeDisposition) -> String {
    use minutes_core::resummarize::MergeDisposition;
    match d {
        MergeDisposition::Carried => "carried".into(),
        MergeDisposition::CarriedWithConflict(c) => format!("carried with conflict: {c}"),
        MergeDisposition::KeptUnmatched => {
            "kept (no match in regenerated set, has user state)".into()
        }
        MergeDisposition::Dropped => "dropped (no match, no user state)".into(),
        MergeDisposition::Ambiguous => {
            "ambiguous identity — not auto-merged, resolve manually".into()
        }
    }
}

fn cmd_resummarize(
    meeting: &str,
    engine: Option<String>,
    opts: minutes_core::resummarize::ResummarizeOptions,
    json: bool,
    config: &Config,
) -> Result<()> {
    // With --json, failures must also reach stdout as an envelope — a bare
    // anyhow bail would leave machine consumers with nothing to parse.
    let fail_json = |stage: &str, error: &dyn std::fmt::Display| -> Result<()> {
        if json {
            let payload = serde_json::json!({
                "applied": false,
                "stage": stage,
                "error": error.to_string(),
            });
            let mut envelope = json_envelope("resummarize", payload);
            envelope.ok = false;
            println!("{}", serde_json::to_string_pretty(&envelope)?);
        }
        Ok(())
    };

    let path = match resolve_single_artifact(meeting, config) {
        Ok(path) => path,
        Err(e) => {
            fail_json("resolve", &e)?;
            return Err(e);
        }
    };

    // Engine override goes through the same choke point the pipeline uses
    // (config.summarization.engine, resolved inside the summarizer) — never
    // a parallel resolution path (#523 maintainer note M1).
    let mut cfg = config.clone();
    if let Some(e) = &engine {
        cfg.summarization.engine = e.clone();
    }

    let apply = opts.apply;
    if opts.refresh.ingest_knowledge && !apply && !json {
        // A refresh only ever follows a real write, so --ingest is inert in
        // preview mode. Say so rather than letting it look like it ran.
        eprintln!("Note: --ingest has no effect without --apply (preview writes nothing).");
    }

    if !json {
        // Cost/privacy transparency: preview still runs the model (M3).
        eprintln!(
            "{} (engine: {}){}...",
            if opts.wait_for_reset {
                "Waiting for the saved usage reset before summarizing once. Press Ctrl-C to cancel"
            } else {
                "Running the summarization model"
            },
            cfg.summarization.engine,
            if apply {
                ""
            } else {
                " (preview only, use --apply to save)"
            }
        );
    }

    let report = match minutes_core::resummarize::resummarize_meeting(&path, &cfg, &opts) {
        Ok(report) => report,
        Err(e) => {
            fail_json("resummarize", &e)?;
            return Err(e.into());
        }
    };

    if json {
        let merge_notes: Vec<serde_json::Value> = report
            .merge_notes
            .iter()
            .map(|n| {
                serde_json::json!({
                    "kind": n.kind,
                    "previous": n.previous,
                    "disposition": describe_merge_disposition(&n.disposition),
                })
            })
            .collect();
        let payload = serde_json::json!({
            "path": report.path.display().to_string(),
            "applied": report.applied,
            "model_invoked": true,
            "engine": report.engine,
            "model": report.model,
            "template": report.template,
            "duration_ms": report.duration_ms,
            "sections_replaced": report.sections_replaced,
            "merge_notes": merge_notes,
            "action_items": report.action_items,
            "decisions": report.decisions,
            "new_ai_body": report.new_ai_body,
            "backup": report.backup.as_ref().map(|p| p.display().to_string()),
            "derived_views": report.refresh.as_ref().map(|refresh| {
                serde_json::json!({
                    "graph_rebuilt": refresh.graph.is_some(),
                    "meetings_indexed": refresh.graph.as_ref().map(|g| g.meeting_count),
                    "search_indexed": refresh.search_indexed,
                    "policy_projections_fresh_on_read": true,
                    "vault_path": refresh.vault.as_ref().map(|p| p.display().to_string()),
                    "qmd_refreshed": refresh.qmd_refreshed,
                    "knowledge_ingested": refresh.knowledge.is_some(),
                    "facts_written": refresh.knowledge.as_ref().map(|k| k.facts_written),
                    "warnings": refresh.warnings,
                })
            }),
        });
        println!(
            "{}",
            serde_json::to_string_pretty(&json_envelope("resummarize", payload))?
        );
        return Ok(());
    }

    println!("Artifact: {}", path.display());
    println!(
        "  engine: {} (model: {}){}",
        report.engine,
        report.model,
        report
            .template
            .as_deref()
            .map(|t| format!(", template: {t}"))
            .unwrap_or_default()
    );
    println!("  summarize stage: {} ms", report.duration_ms);
    if report.sections_replaced.is_empty() {
        println!("  sections: first AI pass (no existing AI sections found)");
    } else {
        println!(
            "  sections replaced: {}",
            report.sections_replaced.join(", ")
        );
    }
    if !report.merge_notes.is_empty() {
        println!("  merge decisions needing eyes:");
        for note in &report.merge_notes {
            println!(
                "    - [{}] \"{}\": {}",
                note.kind,
                note.previous,
                describe_merge_disposition(&note.disposition)
            );
        }
    }
    println!("\n--- regenerated content (## Summary) ---");
    println!("{}", report.new_ai_body.trim_end());
    println!("--- end ---\n");
    if report.applied {
        if let Some(backup) = report.backup.as_ref() {
            println!(
                "  written: {} (backup: {})",
                path.display(),
                backup.display()
            );
        }
        if let Some(refresh) = report.refresh.as_ref() {
            let mut refreshed: Vec<String> = Vec::new();
            if let Some(stats) = refresh.graph.as_ref() {
                refreshed.push(format!("graph ({} meetings)", stats.meeting_count));
            }
            if refresh.search_indexed {
                refreshed.push("search".into());
            }
            if refresh.vault.is_some() {
                refreshed.push("vault".into());
            }
            if refresh.qmd_refreshed {
                refreshed.push("qmd".into());
            }
            if let Some(update) = refresh.knowledge.as_ref() {
                refreshed.push(format!("knowledge ({} facts)", update.facts_written));
            }
            if !refreshed.is_empty() {
                println!("  refreshed: {}", refreshed.join(", "));
            }
            if !refresh.warnings.is_empty() {
                // Deliberately generic: these cover both genuine failures and
                // policy exclusions (a `sensitivity: restricted` artifact is
                // refused by knowledge ingest by design, not stale).
                eprintln!("  the artifact was written; some derived views were not updated:");
                for warning in &refresh.warnings {
                    eprintln!("    - {warning}");
                }
            }
            if !opts.refresh.ingest_knowledge && config.knowledge.enabled {
                println!("  knowledge base not re-ingested — pass --ingest to include it.");
            }
        }
    } else {
        println!("  preview only — the model WAS invoked, but nothing was written.");
        println!("  Re-run with --apply to write.");
    }

    Ok(())
}

fn cmd_clean(meeting: &str, apply: bool, config: &Config) -> Result<()> {
    if apply && !assistant_policy_allows_restricted_content() {
        anyhow::bail!("meeting cleanup mutation is unavailable under the active assistant policy");
    }
    let meetings_dir = &config.output_dir;

    // Resolve which files to clean
    let files: Vec<std::path::PathBuf> = if meeting == "all" {
        // Find all .md files in meetings dir
        let mut found = Vec::new();
        if meetings_dir.exists() {
            for entry in std::fs::read_dir(meetings_dir)? {
                let entry = entry?;
                let path = entry.path();
                if path.extension().is_some_and(|e| e == "md") {
                    found.push(path);
                }
            }
        }
        // Also check memos subdir
        let memos_dir = meetings_dir.join("memos");
        if memos_dir.exists() {
            for entry in std::fs::read_dir(&memos_dir)? {
                let entry = entry?;
                let path = entry.path();
                if path.extension().is_some_and(|e| e == "md") {
                    found.push(path);
                }
            }
        }
        found.sort();
        found
    } else {
        let path = std::path::PathBuf::from(meeting);
        if path.exists() {
            // Containment check: only allow files under the meetings directory
            let canonical = path.canonicalize()?;
            let meetings_canonical = meetings_dir
                .canonicalize()
                .unwrap_or_else(|_| meetings_dir.clone());
            if !canonical.starts_with(&meetings_canonical) {
                anyhow::bail!(
                    "path {} is outside the meetings directory ({})",
                    path.display(),
                    meetings_dir.display()
                );
            }
            vec![canonical]
        } else {
            // Try as a search term
            let filters = minutes_core::search::SearchFilters {
                content_type: None,
                since: None,
                attendee: None,
                intent_kind: None,
                owner: None,
                recorded_by: None,
                include_restricted: assistant_policy_allows_restricted_content(),
            };
            let results = minutes_core::search::search(meeting, config, &filters)?;
            if results.is_empty() {
                anyhow::bail!("no meeting found matching: {}", meeting);
            }
            vec![results[0].path.clone()]
        }
    };

    if files.is_empty() {
        eprintln!("No meeting files found.");
        return Ok(());
    }

    // Authorize the entire batch before the first backup or source mutation.
    // In assistant-deny mode, one restricted/ambiguous entry therefore fails
    // the operation without partially cleaning earlier files.
    let authorized_files: Vec<_> = files
        .iter()
        .map(|path| read_direct_meeting(path, config))
        .collect::<Result<_>>()?;

    let mut total_cleaned = 0;
    let mut total_lines_removed = 0;

    for authorized in &authorized_files {
        let path = &authorized.path;
        let content = &authorized.content;

        // Split into frontmatter + body, find the transcript section
        let (fm, body) = minutes_core::markdown::split_frontmatter(content);

        // Find the "## Transcript" section — must be at start of line to avoid
        // matching "## Transcript" appearing in body text or notes
        let transcript_marker = "\n## Transcript";
        if let Some(transcript_start) = body.find(transcript_marker) {
            let heading_start = transcript_start + 1; // skip the \n
            let transcript_offset = heading_start + "## Transcript".len();
            let before_transcript = &body[..heading_start];

            // Get everything after "## Transcript\n"
            let transcript_text = body[transcript_offset..].trim_start_matches('\n');

            // Check if there's another section after transcript
            let (transcript_part, after_transcript) =
                if let Some(next_section) = transcript_text.find("\n## ") {
                    (
                        &transcript_text[..next_section],
                        Some(&transcript_text[next_section..]),
                    )
                } else {
                    (transcript_text, None)
                };

            // Clean the transcript
            let (cleaned, stats) = minutes_core::transcribe::clean_transcript(transcript_part);

            if stats.lines_removed > 0 {
                reauthorize_direct_meeting_exact(authorized, config)?;
                let filename = path.file_name().unwrap_or_default().to_string_lossy();
                if apply {
                    // Rebuild the file
                    // Reconstruct the file preserving original formatting.
                    // split_frontmatter returns fm with a leading \n — strip it
                    // to avoid inserting a blank line after the opening ---.
                    let mut new_content = String::new();
                    if !fm.is_empty() {
                        new_content.push_str("---\n");
                        new_content.push_str(fm.trim_start_matches('\n'));
                        if !fm.ends_with('\n') {
                            new_content.push('\n');
                        }
                        new_content.push_str("---\n");
                    }
                    // body also starts with \n after the closing --- line
                    new_content.push_str(before_transcript.trim_start_matches('\n'));
                    if !new_content.is_empty() && !new_content.ends_with('\n') {
                        new_content.push('\n');
                    }
                    new_content.push_str("\n## Transcript\n\n");
                    new_content.push_str(&cleaned);
                    if let Some(after) = after_transcript {
                        new_content.push_str(after);
                    }
                    new_content.push('\n');

                    // Backup original before overwriting
                    let backup = path.with_extension("md.bak");
                    std::fs::copy(path, &backup)?;

                    // Atomic write: temp file + rename to avoid corruption
                    // on interrupted writes
                    let tmp_path = path.with_extension("md.tmp");
                    std::fs::write(&tmp_path, &new_content)?;
                    std::fs::rename(&tmp_path, path)?;
                    eprintln!(
                        "  Cleaned {} — removed {} lines ({} → {})",
                        filename,
                        stats.lines_removed,
                        stats.original_lines,
                        stats.after_trailing_trim
                    );
                } else {
                    eprintln!(
                        "  {} — would remove {} lines ({} → {})",
                        filename,
                        stats.lines_removed,
                        stats.original_lines,
                        stats.after_trailing_trim
                    );
                }
                total_cleaned += 1;
                total_lines_removed += stats.lines_removed;
            }
        }
    }

    eprintln!();
    if total_cleaned == 0 {
        eprintln!(
            "All {} meetings are clean — no hallucination loops detected.",
            authorized_files.len()
        );
    } else if apply {
        eprintln!(
            "Cleaned {} meeting(s), removed {} total lines of hallucinated repetition.",
            total_cleaned, total_lines_removed
        );
    } else {
        eprintln!(
            "Found {} meeting(s) with hallucinated repetition ({} lines to remove).",
            total_cleaned, total_lines_removed
        );
        eprintln!("Run with --apply to fix them.");
    }

    Ok(())
}

/// Transcribe an audio file to text and optionally JSON-encode the result.
/// No meeting files are written, no summarization is performed.
fn cmd_transcribe(
    path: &Path,
    output_json: bool,
    do_diarize: bool,
    do_doubt: bool,
    config: &Config,
) -> Result<()> {
    if !path.exists() {
        anyhow::bail!("file not found: {}", path.display());
    }

    // Transcribe with whisper-guard cleanup applied.
    // result.segments carries real centisecond-precision start/end from the engine.
    // result.detected_language carries the language the ASR engine identified.
    let result = minutes_core::transcribe::transcribe(path, config)
        .map_err(|e| anyhow::anyhow!("transcription failed: {}", e))?;
    if result.text.trim().is_empty() {
        eprintln!("No speech found ({})", result.stats.diagnosis());
    }

    let wav_for_doubt = path
        .extension()
        .and_then(|e| e.to_str())
        .is_some_and(|e| e.eq_ignore_ascii_case("wav") || e.eq_ignore_ascii_case("wave"))
        .then_some(path);
    let output = format_transcribe_result_with_doubt(
        &result,
        output_json,
        do_diarize,
        do_doubt,
        &path.display().to_string(),
        wav_for_doubt,
        config,
        || minutes_core::diarize::diarize(path, config),
    )?;
    println!("{output}");
    Ok(())
}

/// Attribute an ASR interval only when every intersecting observation agrees.
#[cfg(test)]
fn transcribe_interval_speaker(
    start: f64,
    end: f64,
    segments: &[minutes_core::diarize::SpeakerSegment],
) -> Option<&str> {
    if !start.is_finite() || !end.is_finite() || start < 0.0 || start >= end {
        return None;
    }
    let mut speaker = None;
    for segment in segments.iter().filter(|segment| {
        segment.start.is_finite()
            && segment.end.is_finite()
            && segment.start >= 0.0
            && segment.start < segment.end
            && segment.start < end
            && segment.end > start
    }) {
        match speaker {
            Some(previous) if previous != segment.speaker.as_str() => return Some("UNKNOWN"),
            None => speaker = Some(segment.speaker.as_str()),
            _ => {}
        }
    }
    speaker
}

/// Keep optional diarization on the shared execution path for both renderers.
/// The injected operation lets regressions prove text mode actually runs it,
/// without loading a model or requiring an audio device in the CLI test suite.
#[cfg(test)]
fn format_transcribe_result(
    result: &minutes_core::transcribe::TranscribeResult,
    output_json: bool,
    do_diarize: bool,
    config: &Config,
    diarize: impl FnOnce() -> Option<minutes_core::diarize::DiarizationResult>,
) -> Result<String> {
    format_transcribe_result_with_doubt(
        result,
        output_json,
        do_diarize,
        false,
        "audio.wav",
        None,
        config,
        diarize,
    )
}

#[allow(clippy::too_many_arguments)]
fn format_transcribe_result_with_doubt(
    result: &minutes_core::transcribe::TranscribeResult,
    output_json: bool,
    do_diarize: bool,
    do_doubt: bool,
    target_label: &str,
    wav_path: Option<&Path>,
    config: &Config,
    diarize: impl FnOnce() -> Option<minutes_core::diarize::DiarizationResult>,
) -> Result<String> {
    let diarization = if do_diarize { diarize() } else { None };
    let doubt = do_doubt.then(|| {
        minutes_core::acoustic_doubt::analyze_transcribe_result(
            target_label,
            result,
            diarization.as_ref(),
            wav_path,
            &minutes_core::acoustic_doubt::DoubtOptions::default(),
        )
    });

    let duration_ms = (result.stats.audio_duration_secs * 1000.0) as u64;

    // Language: CLI override wins; fall back to what the engine detected.
    let language = config
        .transcription
        .language
        .as_deref()
        .map(str::to_owned)
        .or_else(|| result.detected_language.clone())
        .unwrap_or_else(|| "unknown".to_string());

    // Build output segments from the core result (real timestamps, no scraping).
    // When trustworthy word timings are present on a TranscriptSegment, split
    // segments cleanly at mid-segment speaker changes (#1413); otherwise fall
    // back to conservative interval-level abstention.
    let segments: Vec<TranscribeSegmentOutput> = if let Some(dr) = diarization {
        minutes_core::diarize::attribute_transcript_segments(&result.segments, &dr)
            .into_iter()
            .map(|seg| TranscribeSegmentOutput {
                start: seg.start,
                end: seg.end,
                text: seg.text,
                speaker: seg.speaker,
            })
            .collect()
    } else {
        result
            .segments
            .iter()
            .map(|seg| TranscribeSegmentOutput {
                start: seg.start,
                end: seg.end,
                text: seg.text.clone(),
                speaker: None,
            })
            .collect()
    };

    if !output_json {
        let mut rendered = if !do_diarize || segments.is_empty() {
            result.text.trim_end().to_owned()
        } else {
            segments
                .iter()
                .map(|segment| {
                    let seconds = segment.start.max(0.0) as u64;
                    let prefix = segment
                        .speaker
                        .as_ref()
                        .map(|speaker| format!("{speaker}: "))
                        .unwrap_or_default();
                    format!(
                        "[{}:{:02}] {prefix}{}",
                        seconds / 60,
                        seconds % 60,
                        segment.text.trim()
                    )
                })
                .collect::<Vec<_>>()
                .join("\n")
        };
        if let Some(report) = &doubt {
            rendered.push_str("\n\n");
            rendered.push_str(&format_doubt_report_text(report));
        }
        return Ok(rendered);
    }

    // data.text: segment texts joined with newlines (clean, no [m:ss] prefixes).
    // Falls back to result.text when segments are empty (e.g. parakeet engine).
    let clean_text = if segments.is_empty() {
        // Strip [m:ss] prefixes from the existing timestamped text as a fallback
        result
            .text
            .lines()
            .map(|line| {
                if let Some(rest) = line.strip_prefix('[') {
                    if let Some(end) = rest.find(']') {
                        return rest[end + 1..].trim().to_string();
                    }
                }
                line.trim().to_string()
            })
            .filter(|l| !l.is_empty())
            .collect::<Vec<_>>()
            .join("\n")
    } else {
        segments
            .iter()
            .map(|s| s.text.as_str())
            .collect::<Vec<_>>()
            .join("\n")
    };

    let data = TranscribeOutput {
        text: clean_text,
        language,
        segments,
        duration_ms,
        doubt,
    };
    let envelope = json_envelope("transcribe", data);
    Ok(serde_json::to_string_pretty(&envelope)?)
}

fn cmd_process(
    path: &Path,
    content_type: &str,
    title: Option<&str>,
    template: Option<&minutes_core::Template>,
    authorized_input: Option<&minutes_core::pipeline::AuthorizedProcessAudioInput>,
    config: &Config,
) -> Result<()> {
    let ct = match content_type {
        "meeting" => ContentType::Meeting,
        "memo" => ContentType::Memo,
        other => anyhow::bail!("unknown content type: {}. Use 'meeting' or 'memo'.", other),
    };

    let _trace_guard = if minutes_core::process_trace::is_active() {
        None
    } else {
        minutes_core::process_trace::start_process_trace(path, ct, config)
    };
    let status = program_status::ProgramStatus::from_config(config);
    status.report(program_status::State::Working, None, "Processing");
    let last_stage = std::cell::Cell::new(None);
    let report_stage = |stage| {
        last_stage.set(Some(stage));
        status.report(
            program_status::State::Working,
            None,
            program_status::stage_message(stage),
        )
    };
    let result = (|| -> Result<()> {
        if authorized_input.is_none() && !path.exists() {
            anyhow::bail!("file not found: {}", path.display());
        }

        config.ensure_dirs()?;
        let pipeline_result = if let Some(input) = authorized_input {
            minutes_core::pipeline::process_with_template_authorized(
                input,
                ct,
                title,
                config,
                template,
                report_stage,
            )
        } else {
            minutes_core::pipeline::process_with_template(
                path,
                ct,
                title,
                config,
                None,
                template,
                report_stage,
            )
        };
        let result = pipeline_result.map_err(|error| {
            anyhow::anyhow!(minutes_core::pipeline::processing_failure_message(
                last_stage.get(),
                &error.to_string()
            ))
        })?;
        eprintln!("Saved: {}", result.path.display());

        let json = serde_json::to_string_pretty(&serde_json::json!({
            "status": "done",
            "file": result.path.display().to_string(),
            "title": result.title,
            "words": result.word_count,
        }))?;
        println!("{}", json);
        Ok(())
    })();
    match &result {
        Ok(_) => status.report(program_status::State::Done, None, "Processed"),
        Err(_) => status.report(program_status::State::Error, None, "Processing failed"),
    }
    match &result {
        Ok(_) => minutes_core::process_trace::stage("process.done"),
        Err(error) => minutes_core::process_trace::stage_with_extra(
            "process.error",
            serde_json::json!({"error": error.to_string()}),
        ),
    }
    result
}

fn cmd_template(cmd: TemplateCmd) -> Result<()> {
    let resolver = minutes_core::TemplateResolver::new();
    match cmd {
        TemplateCmd::List => {
            let listings = resolver.list();
            if listings.is_empty() {
                eprintln!("No templates installed.");
                return Ok(());
            }
            let slug_width = listings
                .iter()
                .map(|l| l.slug.len())
                .max()
                .unwrap_or(8)
                .max(8);
            let source_width = 8; // "bundled" / "project" / "user"
            println!(
                "{slug:slug_w$}  {src:src_w$}  DESCRIPTION",
                slug = "SLUG",
                src = "SOURCE",
                slug_w = slug_width,
                src_w = source_width,
            );
            for listing in listings {
                println!(
                    "{:slug_w$}  {:src_w$}  {}",
                    listing.slug,
                    listing.source.as_str(),
                    listing.description,
                    slug_w = slug_width,
                    src_w = source_width,
                );
            }
            Ok(())
        }
        TemplateCmd::Show { slug } => {
            let template = resolver
                .resolve(&slug)
                .map_err(|e| anyhow::anyhow!("{}", e))?;
            match template.path.as_ref() {
                Some(path) => {
                    let body = std::fs::read_to_string(path)
                        .map_err(|e| anyhow::anyhow!("could not read {}: {}", path.display(), e))?;
                    print!("{}", body);
                }
                None => {
                    let yaml = serde_yaml::to_string(&template.frontmatter)
                        .map_err(|e| anyhow::anyhow!("could not render template: {}", e))?;
                    println!("---\n{}---\n", yaml);
                    print!("{}", template.body);
                }
            }
            Ok(())
        }
        TemplateCmd::Validate { path } => {
            if !path.exists() {
                anyhow::bail!("file not found: {}", path.display());
            }
            let template =
                minutes_core::Template::load_file(&path, minutes_core::TemplateSource::Project)
                    .map_err(|e| anyhow::anyhow!("{}", e))?;
            println!(
                "OK: template '{}' ({} v{})",
                template.frontmatter.slug, template.frontmatter.name, template.frontmatter.version
            );
            Ok(())
        }
    }
}

/// Process an existing WAV file as a mock recording with full diagnostic output.
/// Bypasses live mic capture — runs diarization, voice matching, and the full
/// pipeline on the provided file so results can be reproduced deterministically.
fn cmd_diagnose(path: &Path, title: Option<&str>, config: &Config) -> Result<()> {
    if !path.exists() {
        anyhow::bail!("file not found: {}", path.display());
    }
    config.ensure_dirs()?;

    eprintln!("=== Diagnose: {} ===", path.display());
    eprintln!();

    // Step 1: Diarization
    eprintln!("--- Diarization ---");
    let diarize_outcome = minutes_core::diarize::diarize_with_context(
        path,
        config,
        minutes_core::diarize::DiarizationContext {
            purpose: minutes_core::diarize::DiarizationPurpose::Auxiliary,
            transcript_windows: None,
        },
    );
    let diarization_embeddings = match &diarize_outcome {
        minutes_core::diarize::DiarizationOutcome::Result(result) => {
            eprintln!("  Speakers: {}", result.num_speakers);
            for seg in &result.segments {
                eprintln!("  [{} {:.1}s–{:.1}s]", seg.speaker, seg.start, seg.end);
            }
            for (label, emb) in &result.speaker_embeddings {
                let rms = (emb.iter().map(|v| v * v).sum::<f32>() / emb.len() as f32).sqrt();
                eprintln!("    {}: {} dims, rms={:.2}", label, emb.len(), rms);
            }
            result.speaker_embeddings.clone()
        }
        minutes_core::diarize::DiarizationOutcome::Skipped { reason } => {
            eprintln!(
                "  Diarization skipped because capture health was degraded: {:?}",
                reason.failure_kind
            );
            eprintln!(
                "  Source: {:?}, confidence: {:?}",
                reason.capture_source, reason.diagnostic_confidence
            );
            std::collections::HashMap::new()
        }
        minutes_core::diarize::DiarizationOutcome::NotConfigured { reason } => {
            eprintln!("  No diarization result: {}", reason.detail());
            std::collections::HashMap::new()
        }
    };

    // Step 2: Voice matching
    eprintln!();
    eprintln!("--- Voice Matching ---");
    if config.voice.enabled && !diarization_embeddings.is_empty() {
        let model_id = minutes_core::voice::model_version(config);
        let profiles = minutes_core::voice::open_db()
            .ok()
            .and_then(|conn| {
                let _ = minutes_core::voice::migrate_legacy_profiles(&conn);
                minutes_core::voice::list_active_profiles(&conn, model_id).ok()
            })
            .unwrap_or_default();

        if profiles.is_empty() {
            eprintln!(
                "  No enrolled voice profiles for {model_id}. Run `minutes voice enroll` first."
            );
        } else {
            eprintln!("  Enrolled profiles ({model_id}): {}", profiles.len());
            for p in &profiles {
                eprintln!("    {} ({})", p.name, p.person_slug);
            }

            let threshold = config.voice.match_threshold;
            eprintln!("  Threshold: {:.2}", threshold);
            eprintln!();

            for (label, emb) in &diarization_embeddings {
                eprintln!("  {} vs enrolled profiles:", label);
                for p in &profiles {
                    let sim = minutes_core::voice::cosine_similarity(emb, &p.embedding);
                    let marker = if sim > threshold { " ✓ MATCH" } else { "" };
                    eprintln!("    → {} : sim={:.4}{}", p.name, sim, marker);
                }
            }
        }
    } else if !config.voice.enabled {
        eprintln!("  Voice matching disabled.");
    } else {
        eprintln!("  No speaker embeddings to match against.");
    }

    // Step 3: Full pipeline
    eprintln!();
    eprintln!("--- Pipeline ---");
    let result = minutes_core::process(path, ContentType::Meeting, title, config)?;
    eprintln!("  Output: {}", result.path.display());
    eprintln!("  Title:  {}", result.title);
    eprintln!("  Words:  {}", result.word_count);
    eprintln!();

    let content = std::fs::read_to_string(&result.path)?;
    println!("{}", content);

    Ok(())
}

#[cfg(feature = "parakeet")]
#[allow(clippy::too_many_arguments)]
fn cmd_parakeet_helper(
    binary: &str,
    model_path: &Path,
    audio_path: &Path,
    vocab_path: &Path,
    model_id: &str,
    gpu: bool,
    fp16: bool,
    vad_path: Option<&Path>,
    vad_threshold: f32,
    config: &Config,
) -> Result<()> {
    ensure_parakeet_cli_selectable()?;
    let resolved_binary = minutes_core::parakeet::resolve_parakeet_binary(
        binary,
        minutes_core::parakeet::ResolveParakeetBinaryMode::WarnAndFallback,
    )
    .map_err(anyhow::Error::msg)?;
    // `transcribe::transcribe_with_parakeet` (the only programmatic caller of
    // this hidden subcommand) only appends `--fp16` when it has decided
    // fp16=true for this invocation. So the flag is monotonically additive:
    // present means "force fp16 on for this run"; absent means "inherit
    // whatever the user's TOML says." Only override the cloned config in
    // the present-and-true case so manual `minutes parakeet-helper`
    // invocations keep honoring `transcription.parakeet_fp16` from disk.
    let config = if fp16 {
        let mut overridden = config.clone();
        overridden.transcription.parakeet_fp16 = true;
        std::borrow::Cow::Owned(overridden)
    } else {
        std::borrow::Cow::Borrowed(config)
    };
    let parsed = minutes_core::transcribe::run_parakeet_cli_structured(
        resolved_binary
            .to_str()
            .ok_or_else(|| anyhow::anyhow!("resolved parakeet binary path is not valid UTF-8"))?,
        model_path,
        audio_path,
        vocab_path,
        model_id,
        gpu,
        vad_path,
        vad_threshold,
        &config,
        &minutes_core::transcribe::DecodeHints::default(),
    )?;
    let envelope = parakeet_helper_envelope("minutes parakeet-helper", parsed);
    println!("{}", serde_json::to_string(&envelope)?);
    Ok(())
}

#[cfg(not(feature = "parakeet"))]
#[allow(clippy::too_many_arguments)]
fn cmd_parakeet_helper(
    _binary: &str,
    _model_path: &Path,
    _audio_path: &Path,
    _vocab_path: &Path,
    _model_id: &str,
    _gpu: bool,
    _fp16: bool,
    _vad_path: Option<&Path>,
    _vad_threshold: f32,
    _config: &Config,
) -> Result<()> {
    ensure_parakeet_cli_selectable()
}

#[cfg(feature = "parakeet")]
#[allow(clippy::too_many_arguments)]
fn cmd_parakeet_benchmark(
    binary: &str,
    model_path: &Path,
    audio_path: &Path,
    vocab_path: &Path,
    model_id: &str,
    gpu: bool,
    vad_path: Option<&Path>,
    vad_threshold: f32,
    config: &Config,
) -> Result<()> {
    ensure_parakeet_cli_selectable()?;
    let helper_bin = std::env::current_exe().unwrap_or_else(|_| PathBuf::from("minutes"));
    let report = minutes_core::transcription_coordinator::benchmark_parakeet(
        &helper_bin,
        binary,
        model_path,
        audio_path,
        vocab_path,
        model_id,
        gpu,
        vad_path,
        vad_threshold,
        config,
    )
    .map_err(anyhow::Error::msg)?;
    let envelope = json_envelope("minutes parakeet-benchmark", report);
    println!("{}", serde_json::to_string_pretty(&envelope)?);
    Ok(())
}

#[cfg(not(feature = "parakeet"))]
#[allow(clippy::too_many_arguments)]
fn cmd_parakeet_benchmark(
    _binary: &str,
    _model_path: &Path,
    _audio_path: &Path,
    _vocab_path: &Path,
    _model_id: &str,
    _gpu: bool,
    _vad_path: Option<&Path>,
    _vad_threshold: f32,
    _config: &Config,
) -> Result<()> {
    ensure_parakeet_cli_selectable()
}

fn ensure_parakeet_cli_selectable() -> Result<()> {
    let capability = minutes_core::pipeline::parakeet_capability(cfg!(feature = "parakeet"));
    if capability.selectable {
        Ok(())
    } else {
        anyhow::bail!(
            "Parakeet cannot receive secure private audio with the installed pathname-only helper ({}). Whisper remains active; rebuilding or installing model assets does not bypass the secure private-audio transport requirement.",
            capability.unavailable_reason()
        )
    }
}

fn cmd_autoresearch_decode_hints(
    corpus: &Path,
    output_root: Option<&Path>,
    engine: Option<&str>,
    json: bool,
) -> Result<()> {
    let options = DecodeHintEvalOptions {
        engine_override: engine.map(|value| value.to_string()),
    };
    let report = autoresearch::run_decode_hint_eval_corpus(corpus, &options)?;

    let request = DecodeHintEvalRequest {
        command: "minutes autoresearch decode-hints".into(),
        generated_at: Local::now().to_rfc3339(),
        corpus_path: corpus.to_path_buf(),
        output_root: output_root
            .map(Path::to_path_buf)
            .unwrap_or_else(autoresearch::default_research_root),
        git_commit: current_git_commit(),
        options,
    };
    let artifacts = autoresearch::write_decode_hint_eval_artifacts(&request, &report)?;
    let failed = !report.failure_messages.is_empty();

    if json {
        #[derive(Serialize)]
        #[serde(rename_all = "camelCase")]
        struct AutoresearchDecodeHintsOutput {
            report: minutes_core::autoresearch::DecodeHintEvalReport,
            artifacts: DecodeHintEvalArtifactPaths,
        }

        let envelope = json_envelope(
            "minutes autoresearch decode-hints",
            AutoresearchDecodeHintsOutput {
                report,
                artifacts: artifacts.clone(),
            },
        );
        println!("{}", serde_json::to_string_pretty(&envelope)?);
    } else {
        println!(
            "{}",
            render_decode_hints_plaintext_summary(&report, &artifacts.run_dir, failed)
        );
    }

    if failed {
        anyhow::bail!(
            "decode hint eval failed; see {}",
            artifacts.summary_md.display()
        );
    }

    Ok(())
}

fn render_decode_hints_plaintext_summary(
    report: &minutes_core::autoresearch::DecodeHintEvalReport,
    artifact_dir: &Path,
    failed: bool,
) -> String {
    let verdict = if failed {
        "FAIL"
    } else if report.totals.cases_allowed_failures > 0 {
        "PASS WITH ALLOWED FAILURES"
    } else {
        "PASS"
    };

    let mut lines = vec![
        format!("Decode hint eval: {verdict}"),
        format!("Cases: {}", report.totals.cases_total),
        format!("Passed: {}", report.totals.cases_passed),
        format!("Failed: {}", report.totals.cases_failed),
        format!("Allowed failures: {}", report.totals.cases_allowed_failures),
        format!("Artifacts: {}", artifact_dir.display()),
    ];

    if failed {
        lines.push(String::new());
        lines.push("Failure messages:".into());
        for failure in &report.failure_messages {
            lines.push(format!("- {failure}"));
        }
    } else if report.totals.cases_allowed_failures > 0 {
        lines.push(String::new());
        lines.push("Allowed-failure cases:".into());
        for case in report
            .cases
            .iter()
            .filter(|case| !case.allowed_failure_reasons.is_empty())
        {
            lines.push(format!(
                "- {}: {}",
                case.id,
                case.allowed_failure_reasons.join("; ")
            ));
        }
    }

    lines.join("\n")
}

fn cmd_autoresearch_compare_decode_hints(
    left: &Path,
    right: &Path,
    output_root: Option<&Path>,
    json: bool,
) -> Result<()> {
    let report = autoresearch::compare_decode_hint_eval_reports(left, right)?;
    let request = DecodeHintEvalComparisonRequest {
        command: "minutes autoresearch compare-decode-hints".into(),
        generated_at: Local::now().to_rfc3339(),
        left_path: left.to_path_buf(),
        right_path: right.to_path_buf(),
        output_root: output_root
            .map(Path::to_path_buf)
            .unwrap_or_else(autoresearch::default_comparison_root),
    };
    let artifacts = autoresearch::write_decode_hint_eval_comparison_artifacts(&request, &report)?;

    if json {
        #[derive(Serialize)]
        #[serde(rename_all = "camelCase")]
        struct AutoresearchDecodeHintsComparisonOutput {
            report: minutes_core::autoresearch::DecodeHintEvalComparisonReport,
            artifacts: DecodeHintEvalComparisonArtifactPaths,
        }

        let envelope = json_envelope(
            "minutes autoresearch compare-decode-hints",
            AutoresearchDecodeHintsComparisonOutput {
                report,
                artifacts: artifacts.clone(),
            },
        );
        println!("{}", serde_json::to_string_pretty(&envelope)?);
    } else {
        println!("Decode hint eval comparison");
        println!("Shared cases: {}", report.totals.shared_cases);
        println!("Added cases: {}", report.totals.added_cases);
        println!("Removed cases: {}", report.totals.removed_cases);
        println!("Improved cases: {}", report.totals.improved_cases);
        println!("Regressed cases: {}", report.totals.regressed_cases);
        println!("Newly passing: {}", report.totals.newly_passing_cases);
        println!("Newly failing: {}", report.totals.newly_failing_cases);
        println!("Artifacts: {}", artifacts.run_dir.display());
    }

    Ok(())
}

fn cmd_autoresearch_list_decode_hints(limit: usize, json: bool) -> Result<()> {
    let runs = autoresearch::list_decode_hint_runs(limit)?;

    if json {
        let envelope = json_envelope("minutes autoresearch list-decode-hints", runs);
        println!("{}", serde_json::to_string_pretty(&envelope)?);
    } else if runs.is_empty() {
        println!("No decode-hint research runs found.");
    } else {
        println!("Recent decode-hint research runs");
        for run in runs {
            println!(
                "- {} [{}] {} cases, {} failed, {} improved, {} regressed, {} newly passing, {} newly failing",
                run.generated_at,
                run.kind,
                run.cases_total,
                run.cases_failed,
                run.improved_cases,
                run.regressed_cases,
                run.newly_passing_cases,
                run.newly_failing_cases
            );
            println!("  status: {}", run.status);
            println!("  source: {}", run.source_path.display());
            println!("  dir: {}", run.run_dir.display());
            println!("  summary: {}", run.summary_path.display());
        }
    }

    Ok(())
}

/// Stable JSON schema describing what this CLI build supports.
///
/// The MCP server probes `minutes capabilities --json` at boot and uses
/// the returned feature flags to decide which tools to register. This is
/// the canonical surface for feature detection (see #183 phase 2); it
/// replaces the earlier strict-equality version check.
///
/// Schema stability: `api_version` bumps only when the wire contract
/// (keys removed, semantics of existing keys changed) breaks in a
/// non-additive way. Adding new feature keys does NOT bump api_version;
/// callers must treat missing keys as `false` so they cope with older
/// CLIs that predate a given feature.
#[derive(Serialize)]
struct CapabilityReport {
    /// Semver version string, e.g. "0.14.0".
    version: String,
    /// Wire-contract version. Currently 1. Only bumps on breaking changes.
    api_version: u32,
    /// Map of feature name to whether this CLI build supports it.
    ///
    /// Alphabetical via `BTreeMap` so JSON output is deterministic and
    /// diffable across versions.
    features: std::collections::BTreeMap<String, bool>,
}

fn build_capability_report() -> CapabilityReport {
    build_capability_report_with_parakeet(minutes_core::pipeline::parakeet_capability(cfg!(
        feature = "parakeet"
    )))
}

fn build_capability_report_with_parakeet(
    parakeet_capability: minutes_core::pipeline::ParakeetCapability,
) -> CapabilityReport {
    // Seed the map with every feature this CLI build supports. The MCP
    // server reads missing keys as "not supported", so adding a key here
    // is additive and safe.
    //
    // Policy: when adding a new MCP-visible surface backed by a CLI
    // subcommand, add its stable feature name here in the same commit.
    // That is the contract the MCP server uses to decide whether to
    // register the corresponding tool.
    let mut features = std::collections::BTreeMap::new();

    // Desktop context surface (new in 0.14.0). Backed by
    // `minutes context activity-summary|search|get-moment`.
    features.insert("activity_summary".into(), true);
    features.insert("search_context".into(), true);
    features.insert("get_moment".into(), true);
    features.insert("screen_context".into(), true);

    // Stable surfaces. Listed explicitly so consumers can probe for
    // them without relying on version-string inference.
    features.insert("add_note".into(), true);
    features.insert("confirm_speaker".into(), true);
    features.insert("consistency_report".into(), true);
    features.insert("consistency_corpus_root_v1".into(), true);
    features.insert("consistency_wiki_v1".into(), true);
    features.insert("acoustic_doubt".into(), true);
    features.insert("extract_audio_clip".into(), true);
    features.insert("copilot_realtime".into(), true);
    features.insert("events_since_seq".into(), true);
    features.insert("get_meeting".into(), true);
    features.insert("get_meeting_insights".into(), true);
    features.insert("get_person_profile".into(), true);
    features.insert("get_status".into(), true);
    features.insert("import_text".into(), true);
    features.insert("ingest_meeting".into(), true);
    features.insert("knowledge_status".into(), true);
    features.insert("list_meetings".into(), true);
    features.insert("list_processing_jobs".into(), true);
    features.insert("list_voices".into(), true);
    features.insert("open_dashboard".into(), true);
    features.insert(
        "process_audio".into(),
        minutes_core::pipeline::private_audio_processing_available(),
    );
    features.insert("qmd_collection_status".into(), false);
    features.insert("read_live_transcript".into(), true);
    features.insert("register_qmd_collection".into(), false);
    features.insert("relationship_map".into(), true);
    features.insert("relationship_map_policy_fresh_v1".into(), true);
    features.insert("policy_projection_worker_v1".into(), true);
    features.insert("person_profile_policy_fresh_v1".into(), true);
    features.insert("research_topic".into(), true);
    features.insert("search_meetings".into(), true);
    features.insert("start_dictation".into(), true);
    features.insert("start_live_transcript".into(), true);
    features.insert("start_recording".into(), true);
    features.insert("stop_dictation".into(), true);
    features.insert("stop_recording".into(), true);
    features.insert("track_commitments".into(), true);

    // Cargo-feature-gated capabilities. Some are surfaced through the
    // feature flags so consumers know the build's runtime support.
    features.insert("parakeet".into(), parakeet_capability.selectable);
    features.insert("parakeet_compiled".into(), parakeet_capability.compiled);
    features.insert(
        "parakeet_platform_supported".into(),
        parakeet_capability.platform_supported,
    );
    features.insert(
        "parakeet_transport_supported".into(),
        parakeet_capability.transport_supported,
    );
    features.insert(
        "parakeet_runtime_available".into(),
        parakeet_capability.runtime_available,
    );
    features.insert("diarize".into(), cfg!(feature = "diarize"));

    // Setup demo fixtures (new in 0.13.3).
    features.insert("setup_demo".into(), true);

    CapabilityReport {
        version: env!("CARGO_PKG_VERSION").to_string(),
        api_version: 1,
        features,
    }
}

fn cmd_capabilities(json: bool) -> Result<()> {
    let report = build_capability_report();

    if json {
        println!("{}", serde_json::to_string_pretty(&report)?);
        return Ok(());
    }

    println!("Minutes CLI capabilities");
    println!("  version: {}", report.version);
    println!("  api_version: {}", report.api_version);
    println!("  features:");
    for (name, supported) in &report.features {
        let marker = if *supported { "yes" } else { "no" };
        println!("    {}: {}", name, marker);
    }
    Ok(())
}

fn semantic_worker(config: &Config) -> Result<minutes_core::semantic::EmbedWorker> {
    use minutes_core::semantic;
    let worker = semantic::worker_path().ok_or_else(|| {
        anyhow::anyhow!(
            "minutes-embed-worker was not found beside this binary (set MINUTES_EMBED_WORKER)"
        )
    })?;
    let model_root = &config.transcription.model_path;
    if !semantic::model_installed(model_root) {
        anyhow::bail!("the semantic search model is not installed; run `minutes semantic setup`");
    }
    Ok(semantic::EmbedWorker::spawn(
        &worker,
        &semantic::model_path(model_root),
        semantic::DIMENSIONS,
    )?)
}

fn cmd_semantic(action: SemanticAction, config: &Config) -> Result<()> {
    use minutes_core::{semantic, semantic_index, semantic_search};
    match action {
        SemanticAction::Setup => {
            let path = semantic::install_model(&config.transcription.model_path)
                .map_err(|e| anyhow::anyhow!(e))?;
            println!("Semantic search model ready: {}", path.display());
        }
        SemanticAction::Sync => {
            let mut worker = semantic_worker(config)?;
            let started = std::time::Instant::now();
            let stats = semantic_search::sync(config, &mut worker, |done, total| {
                if done % 50 == 0 || done == total {
                    eprintln!("  {done}/{total} meetings checked");
                }
                true
            })?;
            println!(
                "Semantic index: {} meetings, {} embedded ({} chunks), {} unchanged, {} removed in {:.0}s",
                stats.meetings,
                stats.embedded,
                stats.chunks,
                stats.unchanged,
                stats.removed,
                started.elapsed().as_secs_f32()
            );
        }
        SemanticAction::Search { query, limit, json } => {
            let mut worker = semantic_worker(config)?;
            let hits = semantic_search::search(
                config,
                &mut worker,
                &query,
                &minutes_core::search::SearchFilters::default(),
                limit,
            )?;
            for (result, score) in hits {
                if json {
                    println!(
                        "{}",
                        serde_json::json!({
                            "score": score,
                            "title": result.title,
                            "date": result.date,
                            "path": result.path,
                            "snippet": result.snippet,
                        })
                    );
                } else {
                    println!(
                        "{score:.3}  {}  ({})",
                        result.title,
                        &result.date[..10.min(result.date.len())]
                    );
                    println!("       {}", result.snippet);
                }
            }
        }
        SemanticAction::Status => {
            let model_root = &config.transcription.model_path;
            println!("Enabled in config: {}", config.search.semantic);
            println!(
                "Model installed:   {}",
                semantic::model_installed(model_root)
            );
            println!(
                "Worker:            {}",
                semantic::worker_path()
                    .map(|p| p.display().to_string())
                    .unwrap_or_else(|| "not found".into())
            );
            let index = semantic_index::SemanticIndex::open(
                &Config::minutes_dir(),
                semantic_search::MODEL_ID,
                semantic::DIMENSIONS,
            )?;
            let (meetings, chunks) = index.counts()?;
            println!("Index:             {meetings} meetings, {chunks} chunks");
        }
        SemanticAction::Clear => {
            semantic_index::clear(&Config::minutes_dir())?;
            println!("Semantic index deleted.");
        }
    }
    Ok(())
}

fn cmd_apple_speech_capabilities(json: bool) -> Result<()> {
    let report = apple_speech::probe_capabilities()?;

    if json {
        let envelope = json_envelope("minutes apple-speech capabilities", report);
        println!("{}", serde_json::to_string_pretty(&envelope)?);
        return Ok(());
    }

    println!("Apple speech capability probe");
    println!("OS: {}", report.os_version);
    println!("Runtime supported: {}", report.runtime_supported);
    println!(
        "SpeechTranscriber available: {}",
        report
            .speech_transcriber
            .is_available
            .map(|value| value.to_string())
            .unwrap_or_else(|| "n/a".into())
    );
    println!(
        "SpeechTranscriber asset status: {}",
        report.speech_transcriber.asset_status
    );
    println!(
        "DictationTranscriber asset status: {}",
        report.dictation_transcriber.asset_status
    );
    if !report.speech_transcriber.installed_locales.is_empty() {
        println!(
            "SpeechTranscriber installed locales: {}",
            report.speech_transcriber.installed_locales.join(", ")
        );
    }
    if !report.dictation_transcriber.installed_locales.is_empty() {
        println!(
            "DictationTranscriber installed locales: {}",
            report.dictation_transcriber.installed_locales.join(", ")
        );
    }
    if !report.notes.is_empty() {
        println!("Notes:");
        for note in &report.notes {
            println!("- {}", note);
        }
    }

    Ok(())
}

fn cmd_apple_speech_benchmark(
    corpus: &Path,
    output_root: Option<&Path>,
    json: bool,
    config: &Config,
) -> Result<()> {
    let report = apple_speech::run_benchmark_corpus(corpus, config)?;
    let request = AppleSpeechBenchmarkRequest {
        command: "minutes apple-speech benchmark".into(),
        generated_at: Local::now().to_rfc3339(),
        corpus_path: corpus.to_path_buf(),
        output_root: output_root
            .map(Path::to_path_buf)
            .unwrap_or_else(apple_speech::default_research_root),
        configured_engine: config.transcription.engine.clone(),
    };
    let artifacts = apple_speech::write_benchmark_artifacts(&request, &report)?;

    if json {
        #[derive(Serialize)]
        #[serde(rename_all = "camelCase")]
        struct AppleSpeechBenchmarkOutput {
            report: minutes_core::apple_speech::AppleSpeechBenchmarkReport,
            artifacts: AppleSpeechBenchmarkArtifactPaths,
        }

        let envelope = json_envelope(
            "minutes apple-speech benchmark",
            AppleSpeechBenchmarkOutput {
                report,
                artifacts: artifacts.clone(),
            },
        );
        println!("{}", serde_json::to_string_pretty(&envelope)?);
        return Ok(());
    }

    println!("Apple speech benchmark complete");
    println!("Cases: {}", report.cases.len());
    println!("Artifacts: {}", artifacts.run_dir.display());
    println!(
        "SpeechTranscriber avg elapsed: {} ms",
        report
            .totals
            .speech_transcriber
            .average_elapsed_ms
            .map(|value| format!("{value:.2}"))
            .unwrap_or_else(|| "n/a".into())
    );
    println!(
        "DictationTranscriber avg elapsed: {} ms",
        report
            .totals
            .dictation_transcriber
            .average_elapsed_ms
            .map(|value| format!("{value:.2}"))
            .unwrap_or_else(|| "n/a".into())
    );
    println!(
        "Whisper avg elapsed: {} ms",
        report
            .totals
            .whisper
            .average_elapsed_ms
            .map(|value| format!("{value:.2}"))
            .unwrap_or_else(|| "n/a".into())
    );
    println!(
        "Parakeet avg elapsed: {} ms",
        report
            .totals
            .parakeet
            .average_elapsed_ms
            .map(|value| format!("{value:.2}"))
            .unwrap_or_else(|| "n/a".into())
    );

    Ok(())
}

fn current_git_commit() -> Option<String> {
    let output = std::process::Command::new("git")
        .args(["rev-parse", "HEAD"])
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::null())
        .output()
        .ok()?;
    if !output.status.success() {
        return None;
    }
    let value = String::from_utf8(output.stdout).ok()?;
    let trimmed = value.trim();
    if trimmed.is_empty() {
        None
    } else {
        Some(trimmed.to_string())
    }
}

fn cmd_watch(dir: Option<&Path>, config: &Config) -> Result<()> {
    config.ensure_dirs()?;

    // Set up Ctrl-C to release the lock and exit cleanly
    ctrlc::set_handler(move || {
        eprintln!("\nStopping watcher...");
        minutes_core::parakeet_sidecar::shutdown_global_parakeet_sidecar();
        // Release the watch lock before exiting
        let lock_path = minutes_core::watch::lock_path();
        std::fs::remove_file(&lock_path).ok();
        // Skip C++ static teardown: a transcription may still hold a live
        // whisper context on the worker thread (#998).
        minutes_core::exit_without_cxx_teardown(0);
    })?;

    // Run watcher directly (blocks until interrupted)
    minutes_core::watch::run(dir, config).map_err(|e| anyhow::anyhow!("{}", e))
}

fn cmd_devices() -> Result<()> {
    let devices = minutes_core::capture::list_input_devices();
    if devices.is_empty() {
        eprintln!("No audio input devices found.");
    } else {
        // Human-readable to stderr, JSON to stdout (consistent with other commands)
        eprintln!("Audio input devices:");
        for d in &devices {
            eprintln!("  {}", d);
        }
    }
    // Headless callers still need valid JSON, not an empty stdout stream.
    let json = serde_json::to_string_pretty(&devices)?;
    println!("{}", json);

    // Platform-specific virtual audio hints
    #[cfg(target_os = "macos")]
    eprintln!("\nTip: Install BlackHole for system audio capture: brew install blackhole-2ch");
    #[cfg(target_os = "windows")]
    eprintln!(
        "\nTip: Call capture needs no extra driver. `minutes record --call` records your microphone and what Windows plays."
    );
    #[cfg(target_os = "linux")]
    eprintln!(
        "\nTip: System audio capture works automatically when PipeWire or PulseAudio is running. \
         Run `minutes sources` for the categorized view."
    );

    Ok(())
}

fn cmd_sources() -> Result<()> {
    use minutes_core::capture::{list_devices_categorized, DeviceCategory};

    let devices = list_devices_categorized();
    if devices.is_empty() {
        eprintln!("No audio input devices found.");
        return Ok(());
    }

    let mics: Vec<_> = devices
        .iter()
        .filter(|d| d.category == DeviceCategory::Microphone)
        .collect();
    let system: Vec<_> = devices
        .iter()
        .filter(|d| d.category == DeviceCategory::SystemAudio)
        .collect();
    let virtual_devs: Vec<_> = devices
        .iter()
        .filter(|d| d.category == DeviceCategory::Virtual)
        .collect();

    eprintln!("Microphones:");
    for d in &mics {
        let marker = if d.is_default { "* " } else { "  " };
        eprintln!(
            "  {}{} ({}Hz, {} ch)",
            marker, d.name, d.sample_rate, d.channels
        );
    }

    if !system.is_empty() {
        eprintln!("\nSystem Audio:");
        for d in &system {
            eprintln!("    {} ({}Hz, {} ch)", d.name, d.sample_rate, d.channels);
        }
    } else {
        eprintln!("\nSystem Audio:");
        #[cfg(target_os = "windows")]
        eprintln!("    What Windows plays (`minutes record --call`, no driver needed)");
        #[cfg(not(target_os = "windows"))]
        eprintln!("    (none detected)");
        #[cfg(target_os = "macos")]
        eprintln!("    Install a loopback driver: brew install blackhole-2ch");
        #[cfg(target_os = "linux")]
        eprintln!(
            "    On PipeWire, your speakers/headphones are the system-audio sources.\n    \
             On PulseAudio, look for source names ending in `.monitor`.\n    \
             If neither shows up here, check `wpctl status` or `pactl list sinks`."
        );
        eprintln!("    Or use the Minutes desktop app for native call capture (no driver needed).");
    }

    if !virtual_devs.is_empty() {
        eprintln!("\nVirtual Devices:");
        for d in &virtual_devs {
            eprintln!("    {} ({}Hz, {} ch)", d.name, d.sample_rate, d.channels);
        }
    }

    // JSON output to stdout
    let json_devices: Vec<serde_json::Value> = devices
        .iter()
        .map(|d| {
            serde_json::json!({
                "name": d.name,
                "category": format!("{:?}", d.category),
                "sample_rate": d.sample_rate,
                "channels": d.channels,
                "is_default": d.is_default,
            })
        })
        .collect();
    println!("{}", serde_json::to_string_pretty(&json_devices)?);

    Ok(())
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct SetupPlan {
    whisper_model: String,
    install_sherpa: bool,
    reason: String,
}

fn setup_plan(explicit_model: Option<&str>, config: &Config) -> SetupPlan {
    #[cfg(feature = "engine-sherpa")]
    let plugin_present = minutes_core::sherpa_plugin::plugin_available();
    #[cfg(not(feature = "engine-sherpa"))]
    let plugin_present = false;

    setup_plan_for(
        explicit_model,
        &config.transcription.model,
        cfg!(all(
            feature = "engine-sherpa",
            target_os = "macos",
            target_arch = "aarch64"
        )) && config.transcription.engine == "auto",
        plugin_present,
    )
}

fn setup_plan_for(
    explicit_model: Option<&str>,
    configured_model: &str,
    sherpa_auto_supported: bool,
    plugin_present: bool,
) -> SetupPlan {
    if let Some(model) = explicit_model {
        return SetupPlan {
            whisper_model: model.to_string(),
            install_sherpa: false,
            reason: format!("--model requests installation of Whisper {model}."),
        };
    }

    if sherpa_auto_supported && plugin_present {
        SetupPlan {
            whisper_model: configured_model.into(),
            install_sherpa: true,
            reason: format!("this Apple Silicon build includes sherpa, so setup will install Parakeet v3 and keep the configured Whisper {configured_model} model. Live and dictation keep their own selections."),
        }
    } else if sherpa_auto_supported {
        SetupPlan {
            whisper_model: configured_model.into(),
            install_sherpa: false,
            reason: format!("this Apple Silicon build includes sherpa but its plugin is missing, so setup will keep Whisper {configured_model}. Install `minutes-macos-arm64-sherpa-shared.tar.gz` or the signed desktop app to get the plugin and Parakeet v3."),
        }
    } else {
        SetupPlan {
            whisper_model: configured_model.into(),
            install_sherpa: false,
            reason: format!("sherpa auto-selection is unavailable on this build or platform, so setup will keep Whisper {configured_model}."),
        }
    }
}

fn is_downloadable_whisper_model(model: &str) -> bool {
    ["tiny", "base", "small", "medium", "large-v3"].contains(&model)
}

fn cmd_setup(model: &str, list: bool, diarization: bool, select_model: bool) -> Result<()> {
    if list {
        eprintln!("Available whisper models:");
        eprintln!("  base     142 MB");
        eprintln!("  small    466 MB   (recommended default)");
        eprintln!("  medium   1.5 GB");
        eprintln!("  large-v3 3.1 GB   (best quality, slower)");
        eprintln!("  tiny      75 MB   (advanced low-resource choice; lower accuracy)");
        eprintln!();
        eprintln!("Speaker diarization:");
        eprintln!("  --diarization                       34 MB   (pyannote-rs: offline segmentation + embedding)");
        eprintln!("  --diarization --model sortformer-ll 469 MB  (NVIDIA Sortformer v2.1-LL: live 1.04 s streaming)");
        eprintln!();
        eprintln!("Neural speech enhancement & target speaker extraction:");
        eprintln!("  --enhance                           8.6 MB  (DeepFilterNet3-ONNX, MIT: 48 kHz neural denoise)");
        eprintln!("  --enhance --model mossformer2-tse   91 MB   (MossFormer2-SS-16K INT8, Apache-2.0: voiceprint TSE)");
        eprintln!("  --enhance --model all              100 MB   (both DeepFilterNet3 + MossFormer2-SS-16K)");
        eprintln!();
        // #1000: this listing used to recommend sherpa unconditionally, including
        // on builds that cannot run it, which is how a bilingual user on the
        // Homebrew build was sent to `--sherpa`.
        if cfg!(feature = "engine-sherpa") {
            eprintln!("Sherpa engine (recommended for multilingual / SOTA, --sherpa):");
            eprintln!(
                "  parakeet-tdt-0.6b-v3-int8  ~670 MB   (in-process, no Python; `minutes setup --sherpa` downloads + enables it)"
            );
        } else {
            eprintln!("Sherpa engine (not available in this build):");
            eprintln!(
                "  parakeet-tdt-0.6b-v3-int8  ~670 MB   (needs a build with `--features engine-sherpa`;"
            );
            eprintln!(
                "                                       `brew install` does not include it. For multilingual"
            );
            eprintln!(
                "                                       audio on this build, use `--model large-v3`.)"
            );
        }
        eprintln!();
        eprintln!("TinyASR engine (opt-in instant multilingual tier, --tinyasr):");
        eprintln!(
            "  13 curated packs (~31-38 MiB each, Apache-2.0, CPU): {}",
            minutes_core::tinyasr_engine::PACK_CATALOG
                .iter()
                .map(|p| p.id)
                .collect::<Vec<_>>()
                .join(", ")
        );
        eprintln!(
            "  Install with: `minutes setup --tinyasr --tinyasr-pack en-es-it-pt` (requires `--features engine-tinyasr` + `minutes-tinyasr-worker`)"
        );
        eprintln!();
        eprintln!("Parakeet.cpp (currently unavailable in Minutes):");
        eprintln!("  --parakeet is retained for CLI compatibility but installs nothing until");
        eprintln!("  the subprocess supports Minutes' sealed private-audio transport.");
        return Ok(());
    }

    if diarization {
        return cmd_setup_diarization(model);
    }

    let valid_models = ["tiny", "base", "small", "medium", "large-v3"];
    if !is_downloadable_whisper_model(model) {
        anyhow::bail!(
            "unknown model: {}. Available: {}",
            model,
            valid_models.join(", ")
        );
    }

    let config = Config::load_strict().map_err(anyhow::Error::msg)?;
    let model_dir = &config.transcription.model_path;
    std::fs::create_dir_all(model_dir)?;

    // MCP clients can start several server processes at once. Each one may
    // discover the same missing model and invoke setup concurrently. Keep the
    // entire setup transaction behind one cross-process lock so those callers
    // re-check the final model after the first download completes instead of
    // truncating each other's shared `.partial` file. The lock also covers the
    // shared VAD download and config update below.
    let _setup_lock = acquire_model_setup_lock(model_dir)?;

    let dest = model_dir.join(format!("ggml-{}.bin", model));
    let expected_min_bytes = minutes_core::transcribe::expected_whisper_model_size_bytes(model);
    let mb = |bytes: u64| bytes as f64 / 1_048_576.0;

    // Helper: treat an existing file as truncated if it's smaller than the
    // expected minimum for this model (issue #229 root cause: a partial
    // download was reported as "already downloaded" and whisper-rs aborted
    // parsing the truncated GGML header). Returns Ok(true) when the
    // existing file should be kept, Ok(false) when it was removed and a
    // re-download is needed.
    let keep_existing = if dest.exists() {
        let actual = std::fs::metadata(&dest)?.len();
        match expected_min_bytes {
            Some(min_bytes) if actual < min_bytes => {
                eprintln!(
                    "Model file at {} is {:.0} MB but the {} model should be at least {:.0} MB.",
                    dest.display(),
                    mb(actual),
                    model,
                    mb(min_bytes),
                );
                eprintln!(
                    "Looks truncated, probably an interrupted download. Removing and refetching."
                );
                std::fs::remove_file(&dest)?;
                false
            }
            _ => {
                eprintln!(
                    "Model already downloaded: {} ({:.0} MB)",
                    dest.display(),
                    mb(actual),
                );
                true
            }
        }
    } else {
        false
    };

    if !keep_existing {
        let url = format!(
            "https://huggingface.co/ggerganov/whisper.cpp/resolve/main/ggml-{}.bin",
            model
        );

        eprintln!("Downloading whisper model: {} ...", model);
        download_file(&url, &dest)?;

        // Validate the freshly downloaded file too. A partial download
        // that ends in a successful HTTP close (rare but possible) would
        // otherwise slip through silently.
        if let Some(min_bytes) = expected_min_bytes {
            let actual = std::fs::metadata(&dest)?.len();
            if actual < min_bytes {
                let _ = std::fs::remove_file(&dest);
                anyhow::bail!(
                    "downloaded model is {:.0} MB but expected at least {:.0} MB for {}; the file was truncated and has been removed. Try running `minutes setup --model {}` again on a stable connection.",
                    mb(actual),
                    mb(min_bytes),
                    model,
                    model,
                );
            }
        }
    }

    if select_model {
        let config_path = Config::config_path();
        Config::upsert_string_setting_at(&config_path, "transcription", "model", model)
            .with_context(|| {
                format!(
                    "failed to save the selected model in {}",
                    config_path.display()
                )
            })?;
        eprintln!(
            "Configured transcription.model = \"{}\" in {}",
            model,
            config_path.display()
        );
    }

    download_vad_models(model_dir)?;

    // Also list available input devices
    let devices = minutes_core::capture::list_input_devices();
    if !devices.is_empty() {
        eprintln!("\nAvailable audio input devices:");
        for d in &devices {
            eprintln!("  {}", d);
        }
    }

    Ok(())
}

fn acquire_model_setup_lock(model_dir: &Path) -> Result<std::fs::File> {
    use fs2::FileExt;

    let lock_path = model_dir.join(".minutes-model-setup.lock");
    let lock = std::fs::OpenOptions::new()
        .create(true)
        .truncate(false)
        .read(true)
        .write(true)
        .open(&lock_path)
        .with_context(|| format!("failed to open model setup lock at {}", lock_path.display()))?;
    lock.lock_exclusive()
        .with_context(|| format!("failed to lock model setup at {}", lock_path.display()))?;
    Ok(lock)
}

fn cmd_setup_vad() -> Result<()> {
    let config = Config::load_strict().map_err(anyhow::Error::msg)?;
    let model_dir = &config.transcription.model_path;
    std::fs::create_dir_all(model_dir)?;

    eprintln!(
        "Downloading Silero VAD model(s) to {} ...",
        model_dir.display()
    );
    download_vad_models(model_dir)?;
    eprintln!("Silero VAD model download step finished.");

    Ok(())
}

fn download_vad_models(model_dir: &Path) -> Result<()> {
    // Auto-download Silero VAD model (prevents transcription loops on non-English audio)
    let vad_dest = model_dir.join("ggml-silero-v6.2.0.bin");
    if !vad_dest.exists() {
        let vad_url =
            "https://huggingface.co/ggml-org/whisper-vad/resolve/main/ggml-silero-v6.2.0.bin";
        eprintln!("Downloading Silero VAD model (~885 KB) ...");
        if let Err(e) = download_file(vad_url, &vad_dest) {
            eprintln!(
                "Warning: VAD model download failed ({}). Transcription will still work \
                 but may produce loops on non-English audio.",
                e
            );
        }
    }

    // Streaming Silero ONNX (used by the OrtSileroVad engine). Only
    // downloaded when this build was compiled with the `vad-ort`
    // feature, since builds without it cannot use the file.
    //
    // Naming note: the file is `silero-vad-v6.2.0.onnx` to mirror the
    // existing ggml file naming convention used by ggml-org's whisper
    // mirror. The actual upstream artifact is from the snakers4
    // `v6.0` git tag — that's the most recent upstream release that
    // ships the ONNX. Keep the URL pinned to a tag, never to a
    // mutable branch, so the schema this code was written against
    // (input [1,576], state [2,1,128], sr i64 scalar, output [1,1])
    // stays stable.
    #[cfg(feature = "vad-ort")]
    {
        let onnx_dest = model_dir.join("silero-vad-v6.2.0.onnx");
        if !onnx_dest.exists() {
            let onnx_url = "https://github.com/snakers4/silero-vad/raw/v6.0/src/silero_vad/data/silero_vad.onnx";
            eprintln!("Downloading Silero VAD ONNX from snakers4 v6.0 tag (~2.3 MB) ...");
            if let Err(e) = download_file(onnx_url, &onnx_dest) {
                eprintln!(
                    "Warning: Silero ONNX download failed ({}). The streaming VAD engine \
                     will not be available; recordings will continue using whisper-rs's \
                     bundled Silero.",
                    e
                );
            }
        }
    }

    Ok(())
}

fn cmd_setup_demo() -> Result<()> {
    let demo_dir = Config::minutes_dir().join("demo");
    let install = demo_data::install_mcp_demo_fixtures(&demo_dir)?;

    if install.updated_fixtures == 0 {
        eprintln!(
            "Demo corpus already ready at: {}",
            install.demo_dir.display()
        );
    } else {
        eprintln!(
            "Demo corpus ready at: {} ({} fixture meetings)",
            install.demo_dir.display(),
            install.total_fixtures
        );
    }

    eprintln!("Use it with MCP or any agent client by pointing MEETINGS_DIR at that folder:");
    eprintln!();
    eprintln!("  {{");
    eprintln!("    \"mcpServers\": {{");
    eprintln!("      \"minutes-demo\": {{");
    eprintln!("        \"command\": \"npx\",");
    eprintln!("        \"args\": [\"minutes-mcp\"],");
    eprintln!(
        "        \"env\": {{ \"MEETINGS_DIR\": \"{}\" }}",
        install.demo_dir.display()
    );
    eprintln!("      }}");
    eprintln!("    }}");
    eprintln!("  }}");
    eprintln!();
    eprintln!("Try asking your agent:");
    eprintln!("  - List the meetings in this corpus.");
    eprintln!("  - What did we decide about pricing? Which decision is current?");
    eprintln!("  - What got killed in the last product prioritization meeting?");
    eprintln!("  - What action items are still open, and who owns each?");
    eprintln!("  - Summarize the Northwind customer thread.");

    Ok(())
}

/// Whether the model at `dest` is the pinned one. A file with another hash (an
/// interrupted or corrupted download) is removed so it can be downloaded again.
fn keep_verified_model(dest: &Path, expected_sha256: &str) -> Result<bool> {
    if !dest.exists() {
        return Ok(false);
    }
    let verified = minutes_core::audio_enhance::verify_sha256(dest, expected_sha256)
        .with_context(|| format!("could not check {}", dest.display()))?;
    if !verified {
        eprintln!(
            "Existing {} failed checksum verification; removing and re-downloading.",
            dest.display()
        );
        std::fs::remove_file(dest)
            .with_context(|| format!("could not remove {}", dest.display()))?;
    }
    Ok(verified)
}

fn cmd_setup_diarization(requested_model: &str) -> Result<()> {
    use minutes_core::diarize;
    use minutes_core::streaming_diarize;

    let mut config = Config::load();
    if requested_model.eq_ignore_ascii_case("sortformer-ll") {
        let model_dir = &config.diarization.model_path;
        std::fs::create_dir_all(model_dir)?;
        let dest = model_dir.join(streaming_diarize::SORTFORMER_LL_FILENAME);
        if keep_verified_model(&dest, streaming_diarize::SORTFORMER_LL_SHA256)? {
            let size = std::fs::metadata(&dest)?.len();
            eprintln!(
                "Already downloaded and verified: {} ({:.1} MB)",
                streaming_diarize::SORTFORMER_LL_FILENAME,
                size as f64 / 1_048_576.0
            );
        } else {
            eprintln!(
                "Downloading streaming Sortformer v2.1-LL (~469 MB, 1.04 s lag): {} ...",
                streaming_diarize::SORTFORMER_LL_FILENAME
            );
            download_file(streaming_diarize::SORTFORMER_LL_URL, &dest)?;
            eprintln!("Verifying SHA-256 ...");
            if !streaming_diarize::verify_model_sha256(
                &dest,
                streaming_diarize::SORTFORMER_LL_SHA256,
            )? {
                let _ = std::fs::remove_file(&dest);
                anyhow::bail!(
                    "SHA-256 verification failed for {}; removed partial/corrupted file",
                    dest.display()
                );
            }
            eprintln!("Streaming Sortformer v2.1-LL installed and verified.");
        }

        eprintln!("\nTo enable live streaming diarization, add to ~/.config/minutes/config.toml:");
        eprintln!("  [live_transcript]");
        eprintln!("  streaming_diarize = true");
        eprintln!("  streaming_diarize_config = \"callhome\"");
        if streaming_diarize::resolve_sidecar_binary(
            config.live_transcript.streaming_diarize_bin.as_deref(),
        )
        .is_none()
        {
            eprintln!(
                "\nNote: `minutes-diarize-sidecar` binary was not found on PATH or in ~/.minutes/bin/."
            );
            eprintln!(
                "Build it from `sidecars/diarize-streaming/` (`cargo build --release`) and place it in ~/.minutes/bin/minutes-diarize-sidecar."
            );
        }
        return Ok(());
    }

    let selected_model = if requested_model == "small" {
        config.diarization.model.clone()
    } else {
        requested_model.to_string()
    };
    let model_info = diarize::diarization_model_info(&selected_model).ok_or_else(|| {
        anyhow::anyhow!(
            "unknown diarization model: {}. Available: {}, sortformer-ll",
            selected_model,
            diarize::DIARIZATION_MODEL_NAMES.join(", ")
        )
    })?;
    config.diarization.model = selected_model;
    let emb_info = diarize::embedding_model_for_config(&config);
    let model_dir = &config.diarization.model_path;
    std::fs::create_dir_all(model_dir)?;

    eprintln!("Diarization model set: {}", model_info.name);
    eprintln!(
        "Embedding model: {} ({})",
        emb_info.version, emb_info.filename
    );

    let models: [(&str, &str, &str); 2] = [
        (
            model_info.segmentation_filename,
            model_info.segmentation_url,
            "segmentation",
        ),
        (emb_info.filename, emb_info.url, "speaker embedding"),
    ];

    let mut all_exist = true;
    for (filename, url, label) in &models {
        let dest = model_dir.join(filename);
        if dest.exists() {
            let size = std::fs::metadata(&dest)?.len();
            eprintln!(
                "Already downloaded: {} ({:.1} MB)",
                filename,
                size as f64 / 1_048_576.0
            );
        } else {
            all_exist = false;
            eprintln!("Downloading {} model: {} ...", label, filename);
            download_file(url, &dest)?;
        }
    }

    if all_exist {
        eprintln!("\nAll diarization models are installed.");
    } else {
        eprintln!("\nDiarization models installed.");
    }

    eprintln!("\nTo enable speaker diarization, add to ~/.config/minutes/config.toml:");
    eprintln!("  [diarization]");
    eprintln!("  engine = \"pyannote-rs\"");
    eprintln!("  model = \"{}\"", model_info.name);
    if model_info.name == diarize::DIARIZATION_MODEL_LEGACY {
        eprintln!("  # embedding_model = \"cam++-lm\"  # or \"cam++\" for the lighter original");
    }

    Ok(())
}

fn cmd_setup_enhance(requested_model: &str) -> Result<()> {
    use minutes_core::audio_enhance;

    let normalized = requested_model.trim().to_ascii_lowercase();
    let install_df = matches!(normalized.as_str(), "deepfilternet3" | "all");
    let install_tse = matches!(normalized.as_str(), "mossformer2-tse" | "all");
    if !install_df && !install_tse {
        anyhow::bail!(
            "unknown enhancement model: {}. Available: deepfilternet3, mossformer2-tse, all",
            requested_model
        );
    }

    let config = Config::load();
    let model_dir = audio_enhance::enhance_models_dir(&config);
    std::fs::create_dir_all(&model_dir)?;
    let _setup_lock = acquire_model_setup_lock(&model_dir)?;

    let mut files: Vec<(&str, &str, &str, &str)> = Vec::new();
    if install_df {
        files.push((
            audio_enhance::DEEPFILTERNET3_MODEL_FILENAME,
            audio_enhance::DEEPFILTERNET3_MODEL_URL,
            audio_enhance::DEEPFILTERNET3_MODEL_SHA256,
            "DeepFilterNet3-ONNX (~8.6 MB, MIT)",
        ));
        files.push((
            audio_enhance::DEEPFILTERNET3_AUX_FILENAME,
            audio_enhance::DEEPFILTERNET3_AUX_URL,
            audio_enhance::DEEPFILTERNET3_AUX_SHA256,
            "DeepFilterNet3 ERB/Vorbis constants (~127 KB, MIT)",
        ));
    }
    if install_tse {
        files.push((
            audio_enhance::MOSSFORMER2_SS_FILENAME,
            audio_enhance::MOSSFORMER2_SS_URL,
            audio_enhance::MOSSFORMER2_SS_SHA256,
            "MossFormer2-SS-16K INT8 (~91 MB, Apache-2.0)",
        ));
    }

    for (filename, url, expected_sha256, label) in files {
        let dest = model_dir.join(filename);
        if keep_verified_model(&dest, expected_sha256)? {
            let size = std::fs::metadata(&dest)?.len();
            eprintln!(
                "Already downloaded and verified: {} ({:.2} MB)",
                filename,
                size as f64 / 1_048_576.0
            );
            continue;
        }
        eprintln!("Downloading {} ...", label);
        download_file(url, &dest)?;
        eprintln!("Verifying SHA-256 for {} ...", filename);
        if !audio_enhance::verify_sha256(&dest, expected_sha256)? {
            let _ = std::fs::remove_file(&dest);
            anyhow::bail!(
                "SHA-256 verification failed for {}; removed partial/corrupted file",
                dest.display()
            );
        }
        eprintln!("Verified: {}", dest.display());
    }

    eprintln!("\nEnhancement models ready in {}", model_dir.display());
    if install_df {
        eprintln!("\nDeepFilterNet3 is now active automatically whenever");
        eprintln!(
            "[transcription].noise_reduction = true and denoise_engine = \"auto\" (default)."
        );
    }
    if install_tse {
        eprintln!("\nTo enable opt-in voiceprint-gated Target Speaker Extraction,");
        eprintln!("enroll your voiceprint (`minutes voice enroll`) and add to ~/.config/minutes/config.toml:");
        eprintln!("  [transcription]");
        eprintln!("  target_speaker_extraction = true");
    }
    Ok(())
}

/// Reject the retained Parakeet setup command until a secure byte transport
/// exists. The historical installer remains below the shared gate so a future
/// transport can re-enable it without silently changing the CLI contract.
fn cmd_setup_parakeet(model: &str) -> Result<()> {
    let valid_models = VALID_PARAKEET_MODELS;
    if !valid_models.contains(&model) {
        anyhow::bail!(
            "unknown parakeet model: {}. Available: {}",
            model,
            valid_models.join(", ")
        );
    }

    // Reject before creating install directories or writing metadata. The
    // pathname-only Parakeet process cannot consume Minutes' private-audio
    // capability, so installing assets cannot make the backend selectable.
    ensure_parakeet_cli_selectable()?;

    let config = Config::default();
    let model_dir = parakeet::install_dir(&config, model);
    std::fs::create_dir_all(&model_dir)?;

    let dest_model = model_dir.join(parakeet::default_model_filename(model));
    let dest_vocab_name = parakeet::default_tokenizer_filename(model);
    let dest_vocab = model_dir.join(&dest_vocab_name);
    let native_vad_dest = parakeet::installs_root(&config).join("silero_vad_v5.safetensors");

    // Map model name to HuggingFace repo
    let hf_repo = match model {
        "tdt-ctc-110m" => "nvidia/parakeet-tdt_ctc-110m",
        "tdt-600m" => "nvidia/parakeet-tdt-0.6b-v3",
        _ => unreachable!(),
    };

    // Check if model already exists
    let model_exists = dest_model.exists();
    let vocab_exists = dest_vocab.exists();

    if model_exists && vocab_exists {
        let size = std::fs::metadata(&dest_model)?.len();
        eprintln!(
            "Model already set up: {} ({:.0} MB)",
            dest_model.display(),
            size as f64 / 1_048_576.0
        );
        eprintln!("Vocab file: {}", dest_vocab.display());
        if let Ok(metadata_path) =
            parakeet::write_install_metadata(&config, model, &dest_model, &dest_vocab)
        {
            eprintln!("Metadata file: {}", metadata_path.display());
        }
    } else {
        eprintln!("Parakeet model setup: {}", model);
        eprintln!();
        eprintln!("Parakeet models require a one-time conversion from NVIDIA's .nemo format.");
        eprintln!("Follow these steps:");
        eprintln!();
        eprintln!("  Install directory:");
        eprintln!("    {}", model_dir.display());
        eprintln!();
        eprintln!("  Step 1: Clone parakeet.cpp");
        eprintln!("    git clone https://github.com/Frikallo/parakeet.cpp");
        eprintln!("    cd parakeet.cpp");
        eprintln!();
        eprintln!("  Step 2: Download the .nemo model from HuggingFace");
        eprintln!(
            "    hf download {} --include '*.nemo' --local-dir .",
            hf_repo
        );
        eprintln!();
        eprintln!("  Step 3: Convert to safetensors");
        let convert_model_arg = match model {
            "tdt-ctc-110m" => "110m-tdt-ctc",
            "tdt-600m" => "600m-tdt",
            _ => unreachable!(),
        };
        eprintln!(
            "    python scripts/convert_nemo.py *.nemo -o {} --model {}",
            dest_model.display(),
            convert_model_arg
        );
        eprintln!();
        eprintln!("  Step 4: Extract the SentencePiece tokenizer vocab");
        eprintln!("    tar xf *.nemo --wildcards --no-anchored '*tokenizer.vocab'");
        eprintln!("    cp *_tokenizer.vocab {}", dest_vocab.display());
        eprintln!();
        eprintln!("  Step 5: Build and install the parakeet binary");
        eprintln!("    mkdir build && cd build && cmake .. && make -j");
        eprintln!("    cp parakeet /usr/local/bin/");

        if model_exists {
            eprintln!();
            eprintln!(
                "Note: model file already present at {}",
                dest_model.display()
            );
        }
        if vocab_exists {
            eprintln!(
                "Note: vocab file already present at {}",
                dest_vocab.display()
            );
        }
    }

    if !native_vad_dest.exists() {
        if let Some(parent) = native_vad_dest.parent() {
            std::fs::create_dir_all(parent)?;
        }
        std::fs::write(&native_vad_dest, PARAKEET_NATIVE_VAD_WEIGHTS)?;
        let size = std::fs::metadata(&native_vad_dest)?.len();
        eprintln!(
            "Installed native Parakeet VAD weights: {} ({:.1} MB)",
            native_vad_dest.display(),
            size as f64 / 1_048_576.0
        );
    } else {
        let size = std::fs::metadata(&native_vad_dest)?.len();
        eprintln!(
            "Native Parakeet VAD weights already installed: {} ({:.1} MB)",
            native_vad_dest.display(),
            size as f64 / 1_048_576.0
        );
    }

    // Verify parakeet binary is available
    eprintln!();
    match minutes_core::parakeet::resolve_parakeet_binary(
        "parakeet",
        minutes_core::parakeet::ResolveParakeetBinaryMode::WarnAndFallback,
    ) {
        Ok(path) => {
            eprintln!("Resolved parakeet binary: {}", path.display());
        }
        Err(_) => {
            eprintln!("Warning: no working `parakeet` binary was found.");
            eprintln!("See: https://github.com/Frikallo/parakeet.cpp");
        }
    }

    // Report warm-server discovery honestly. The current pathname-only
    // server cannot receive Minutes' anonymous private-audio capability,
    // so discovery is informational until exact descriptor transport exists.
    match minutes_core::parakeet_sidecar::resolve_server_binary("parakeet") {
        Some(path) => {
            eprintln!("Detected optional example-server: {}", path.display());
            eprintln!(
                "Parakeet remains unavailable: no retained subprocess transport can safely receive Minutes' sealed private audio."
            );
        }
        None => {
            eprintln!(
                "Optional `example-server` not found; Parakeet would remain unavailable even if installed until a sealed byte transport exists."
            );
        }
    }

    eprintln!();
    eprintln!("To use parakeet, add to ~/.config/minutes/config.toml:");
    eprintln!("  [transcription]");
    eprintln!("  engine = \"parakeet\"");
    eprintln!("  parakeet_model = \"{}\"", model);
    eprintln!("  parakeet_vocab = \"{}\"", dest_vocab_name);
    // Print parakeet_binary too. Users who installed parakeet.cpp from
    // source typically land at ~/.local/bin/parakeet, which is reachable
    // from a Terminal-launched CLI but NOT from a Finder/Spotlight/Dock-
    // launched desktop app (different PATH). Spelling the binary out in
    // the config footer prevents the "minutes works in terminal, app
    // says binary-not-found" class of issue.
    eprintln!(
        "  parakeet_binary = \"<absolute path to parakeet, e.g. /home/you/.local/bin/parakeet>\""
    );

    Ok(())
}

/// Install and select the verified Orukeet release for the sherpa engine.
fn cmd_setup_orukeet(config: &Config) -> Result<()> {
    cmd_setup_orukeet_with(
        config,
        &Config::config_path(),
        minutes_core::orukeet::install,
    )
}

fn cmd_setup_orukeet_with(
    config: &Config,
    config_path: &Path,
    install: impl FnOnce(&Path) -> std::result::Result<PathBuf, String>,
) -> Result<()> {
    let dir = install(&config.transcription.model_path).map_err(anyhow::Error::msg)?;
    // Reload after the long download, preserving edits made by the desktop app.
    // A malformed config must remain untouched rather than be replaced by defaults.
    let mut selected = Config::load_strict_from(config_path).map_err(anyhow::Error::msg)?;
    selected.transcription.engine = "sherpa".to_string();
    selected.transcription.sherpa_model_dir = dir.to_string_lossy().into_owned();
    selected.save_to(config_path)?;
    eprintln!("Orukeet ready in {}", dir.display());
    if !cfg!(feature = "engine-sherpa") {
        eprintln!(
            "This build needs --features engine-sherpa and the sherpa plugin to use Orukeet."
        );
    }
    Ok(())
}

fn ensure_legacy_sherpa_target(dir: &Path) -> Result<()> {
    let mut managed = dir
        .file_name()
        .is_some_and(|name| name == minutes_core::orukeet::MODEL_DIRECTORY);
    match dir.canonicalize() {
        Ok(resolved) => {
            managed |= resolved
                .file_name()
                .is_some_and(|name| name == minutes_core::orukeet::MODEL_DIRECTORY);
        }
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
        Err(error) => return Err(error.into()),
    }
    for marker in ["manifest.json", ".install.lock"] {
        match std::fs::symlink_metadata(dir.join(marker)) {
            Ok(_) => managed = true,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
            Err(error) => return Err(error.into()),
        }
    }
    if managed {
        anyhow::bail!(
            "Refusing an unverified sherpa download into manifest-managed directory {}. \
             Repair Orukeet with `minutes setup --sherpa-model orukeet`, or choose a separate \
             transcription.sherpa_model_dir for the stock Parakeet model.",
            dir.display()
        );
    }
    Ok(())
}

/// Download the sherpa-onnx parakeet-tdt-0.6b-v3 (int8) model for the opt-in
/// `engine-sherpa` transcription engine into the resolved model directory.
fn cmd_setup_sherpa(config: &Config, select_sherpa: bool) -> Result<()> {
    // Protecting a managed install comes first. It reads the target directory
    // and writes nothing, so it is free to run even on a build that cannot use
    // sherpa, and pointing `--sherpa` at an orukeet install must keep saying so
    // rather than being swallowed by the capability refusal below.
    let dir = minutes_core::sherpa_engine::model_dir(config);
    ensure_legacy_sherpa_target(&dir)?;

    // Issue #1000. `--sherpa` used to download the model and write
    // `engine = "sherpa"` first, then print a note that this build cannot run
    // sherpa. On the Homebrew install path that is the default outcome: the
    // formula builds without `--features engine-sherpa`, `setup --list`
    // recommends sherpa for multilingual work, and following that advice left a
    // reporter with 639 MB of unusable model and a config value the binary
    // silently ignores from then on.
    //
    // Refuse before spending either. Writing a config value the running binary
    // knows it cannot honor is what turns a missing feature into a silent wrong
    // result, and the only downstream trace was a `processing_warnings` entry
    // in each meeting's frontmatter.
    //
    // This gates the explicit `--sherpa` request only. Plain `setup` reaches
    // here through `setup_plan`, which already checks the same capability and
    // sets `install_sherpa` accordingly.
    if select_sherpa && !cfg!(feature = "engine-sherpa") {
        anyhow::bail!(
            "This build of Minutes was compiled without the sherpa engine, so it cannot run \
             Parakeet v3. Nothing was downloaded and your config was not changed.\n\n\
             The Homebrew formula builds without it today, so `brew install` produces such a \
             build. To use sherpa, install the signed desktop app or \
             `minutes-macos-arm64-sherpa-shared.tar.gz` from a release, or build from source with \
             `cargo install --path crates/cli --features engine-sherpa`.\n\n\
             Whisper handles multilingual audio in the meantime: `minutes setup --model large-v3`."
        );
    }

    eprintln!("Installing sherpa-onnx parakeet-tdt-0.6b-v3 (int8) model");
    eprintln!("  Dir: {}", dir.display());
    std::fs::create_dir_all(&dir)
        .map_err(|e| anyhow::anyhow!("failed to create model dir {}: {}", dir.display(), e))?;
    let base =
        "https://huggingface.co/csukuangfj/sherpa-onnx-nemo-parakeet-tdt-0.6b-v3-int8/resolve/main";
    for (file, min) in minutes_core::sherpa_engine::MODEL_FILES {
        let dest = dir.join(file);
        // Skip only if the file already meets its size floor; re-download
        // zero-byte / truncated leftovers instead of trusting existence alone.
        if dest.metadata().map(|m| m.len() >= min).unwrap_or(false) {
            eprintln!("  {file} already present, skipping");
            continue;
        }
        eprintln!("Downloading {file} ...");
        download_file(&format!("{base}/{file}"), &dest)?;
    }
    if !minutes_core::sherpa_engine::model_files_present(&dir) {
        anyhow::bail!(
            "sherpa model install incomplete; some files are missing in {}",
            dir.display()
        );
    }
    eprintln!("\nSherpa model ready.");

    // Explicit `--sherpa` keeps the one-command UX and selects sherpa. Plain setup
    // installs the model for `engine = "auto"` without overwriting an existing
    // engine choice.
    let mut cfg = Config::load();
    if select_sherpa && cfg.transcription.engine != "sherpa" {
        cfg.transcription.engine = "sherpa".to_string();
        match cfg.save() {
            Ok(()) => eprintln!(
                "Set transcription.engine = \"sherpa\" in {}",
                Config::config_path().display()
            ),
            Err(e) => eprintln!(
                "(could not write config: {e}). Set transcription.engine = \"sherpa\" manually in {}",
                Config::config_path().display()
            ),
        }
    }
    // Reaching here with `--sherpa` means the feature is compiled in, so the
    // only remaining gap is the plugin dylib, which is installable without a
    // rebuild. That case stays a note rather than a refusal.
    #[cfg(feature = "engine-sherpa")]
    if select_sherpa && !minutes_core::sherpa_plugin::plugin_available() {
        eprintln!(
            "Note: the sherpa plugin library is not installed, so transcription falls back to \
             whisper until it is. Install `minutes-macos-arm64-sherpa-shared.tar.gz` or the signed \
             desktop app, or build `crates/sherpa-plugin`."
        );
    }
    Ok(())
}

/// Update ONLY meeting transcription settings for `engine = "tinyasr"`.
/// Never mutates `dictation.*` so streaming dictation stays isolated (RFC 0012).
fn apply_tinyasr_setup(cfg: &mut Config, pack_id: &str) {
    cfg.transcription.engine = "tinyasr".to_string();
    cfg.transcription.tinyasr_pack = pack_id.to_string();
}

fn cmd_setup_tinyasr(config: &Config, pack_id: Option<&str>) -> Result<()> {
    if !cfg!(feature = "engine-tinyasr") {
        anyhow::bail!(
            "This build of Minutes was compiled without `engine-tinyasr`, so it cannot run \
             TinyASR multilingual packs. Nothing was downloaded and your config was not changed.\n\n\
             Build with `--features engine-tinyasr` and build/install `minutes-tinyasr-worker`."
        );
    }

    let requested = pack_id.unwrap_or(&config.transcription.tinyasr_pack);
    let pack = minutes_core::tinyasr_engine::find_pack(requested).ok_or_else(|| {
        let valid = minutes_core::tinyasr_engine::PACK_CATALOG
            .iter()
            .map(|p| p.id)
            .collect::<Vec<_>>()
            .join(", ");
        anyhow::anyhow!("unknown TinyASR pack '{requested}'. Available packs: {valid}")
    })?;

    let dir = minutes_core::tinyasr_engine::pack_generation_dir(config, pack);
    eprintln!(
        "Installing {} ({}, ~{} MiB compressed)",
        pack.display_name,
        minutes_core::tinyasr_engine::TINYASR_LICENSE_ID,
        pack.gz_bytes / (1024 * 1024)
    );
    eprintln!("  Languages: {}", pack.languages.join(", "));
    eprintln!("  Dir: {}", dir.display());
    let paths = minutes_core::tinyasr_engine::install_pack(config, pack)
        .map_err(|e| anyhow::anyhow!("tinyasr pack install failed: {e}"))?;
    eprintln!(
        "\nVerified TinyASR pack ready at {}",
        paths.model_path.display()
    );
    eprintln!("  Shared VAD: {}", paths.vad_path.display());
    eprintln!("  Shared LID: {}", paths.lid_path.display());

    if minutes_core::tinyasr_engine::worker_available() {
        let mut cfg = Config::load();
        apply_tinyasr_setup(&mut cfg, pack.id);
        match cfg.save() {
            Ok(()) => eprintln!(
                "Set transcription.engine = \"tinyasr\" and transcription.tinyasr_pack = \"{}\" in {} (dictation settings unchanged).",
                pack.id,
                Config::config_path().display()
            ),
            Err(e) => eprintln!(
                "(could not write config: {e}). Set transcription.engine = \"tinyasr\" and transcription.tinyasr_pack = \"{}\" manually in {}",
                pack.id,
                Config::config_path().display()
            ),
        }
    } else {
        eprintln!(
            "Note: the supervised worker binary ({}) is not installed beside this binary yet, so \
             your active engine in {} was left unchanged.\n\
             Build `cargo build --release --manifest-path crates/tinyasr-worker/Cargo.toml` and \
             place `{}` beside `minutes` (or set `{}`), then re-run `minutes setup --tinyasr --tinyasr-pack {}`.",
            minutes_core::tinyasr_engine::worker_file_name(),
            Config::config_path().display(),
            minutes_core::tinyasr_engine::worker_file_name(),
            minutes_core::tinyasr_engine::WORKER_BIN_ENV,
            pack.id,
        );
    }

    if !minutes_core::transcribe::whisper_model_installed(config) {
        eprintln!(
            "Note: Whisper fallback model '{}' is not installed yet. Run `minutes setup` so \
             Whisper fallback is ready if TinyASR cannot decode a clip.",
            config.transcription.model
        );
    }
    Ok(())
}

fn cmd_setup_transcribe(config: &Config) -> Result<()> {
    if !cfg!(feature = "engine-transcribe") {
        anyhow::bail!(
            "This build of Minutes was compiled without `engine-transcribe`, so it cannot run \
             transcribe.cpp GGUF models. Nothing was downloaded and your config was not changed.\n\n\
             Build with `--features engine-transcribe` (plus `crates/transcribe-plugin`) or install \
             a release archive that includes the transcribe plugin."
        );
    }

    let model = minutes_core::transcribe_engine::configured_catalog_model(config)
        .unwrap_or(&minutes_core::transcribe_engine::CATALOG[0]);
    let dir = minutes_core::transcribe_engine::model_generation_dir(config, model);
    eprintln!(
        "Installing {} ({}, ~{} MiB)",
        model.display_name,
        model.license_id,
        model.weights.bytes / (1024 * 1024)
    );
    eprintln!("  Dir: {}", dir.display());
    let weights_path = minutes_core::transcribe_engine::install_catalog_model(config, model)
        .map_err(|e| anyhow::anyhow!("transcribe model install failed: {e}"))?;
    eprintln!("\nVerified GGUF model ready at {}", weights_path.display());

    #[cfg(feature = "engine-transcribe")]
    let plugin_ready = minutes_core::transcribe_plugin::plugin_available();
    #[cfg(not(feature = "engine-transcribe"))]
    let plugin_ready = false;

    if plugin_ready {
        let mut cfg = Config::load();
        cfg.transcription.engine = "transcribe".to_string();
        cfg.transcription.transcribe_model = model.id.to_string();
        match cfg.save() {
            Ok(()) => eprintln!(
                "Set transcription.engine = \"transcribe\" in {}",
                Config::config_path().display()
            ),
            Err(e) => eprintln!(
                "(could not write config: {e}). Set transcription.engine = \"transcribe\" manually in {}",
                Config::config_path().display()
            ),
        }
    } else {
        #[cfg(feature = "engine-transcribe")]
        eprintln!(
            "Note: the transcribe plugin library ({}) is not installed beside this binary yet, so \
             your active engine in {} was left unchanged.\n\
             Install the matching `minutes-transcribe-plugin-*` archive beside `minutes`, then \
             set `transcription.engine = \"transcribe\"` or re-run `minutes setup --transcribe`.",
            minutes_core::transcribe_plugin::plugin_file_name(),
            Config::config_path().display()
        );
    }

    if !minutes_core::transcribe::whisper_model_installed(config) {
        eprintln!(
            "Note: Whisper fallback model '{}' is not installed yet. Run `minutes setup` so \
             Whisper fallback is ready if transcribe.cpp cannot decode a clip.",
            config.transcription.model
        );
    }
    Ok(())
}

/// Update ONLY dictation settings for `transcribe` streaming dictation.
/// Never mutates `transcription.engine` or `transcription.transcribe_model`
/// so meeting transcription stays isolated (RFC 0011, Astra P1-12).
fn apply_dictation_transcribe_setup(cfg: &mut Config, model_id: &str) {
    cfg.dictation.backend = "transcribe".to_string();
    cfg.dictation.transcribe_model = model_id.to_string();
    cfg.dictation.auto_engine_migrated = true;
}

fn cmd_setup_transcribe_dictation(config: &Config) -> Result<()> {
    if !cfg!(feature = "engine-transcribe") {
        anyhow::bail!(
            "This build of Minutes was compiled without `engine-transcribe`, so it cannot run \
             transcribe.cpp streaming dictation models. Nothing was downloaded and your config was \
             not changed.\n\n\
             Build with `--features engine-transcribe` (plus `crates/transcribe-plugin`) or install \
             a release archive that includes the transcribe plugin."
        );
    }

    let model = minutes_core::transcribe_engine::catalog_model_for_dictation(
        &config.dictation.transcribe_model,
    )
    .filter(|m| m.allow_streaming_dictation)
    .or_else(|| {
        minutes_core::transcribe_engine::catalog_model_for_dictation(
            minutes_core::transcribe_engine::DEFAULT_DICTATION_STREAM_MODEL_ID,
        )
    })
    .ok_or_else(|| anyhow::anyhow!("default streaming dictation model missing from catalog"))?;

    let dir = minutes_core::transcribe_engine::model_generation_dir(config, model);
    eprintln!(
        "Installing {} ({}, ~{} MiB)",
        model.display_name,
        model.license_id,
        model.weights.bytes / (1024 * 1024)
    );
    eprintln!("  Licensed by NVIDIA Corporation under the NVIDIA Open Model License");
    eprintln!("  Dir: {}", dir.display());
    let weights_path = minutes_core::transcribe_engine::install_catalog_model(config, model)
        .map_err(|e| anyhow::anyhow!("transcribe dictation model install failed: {e}"))?;
    eprintln!(
        "\nVerified streaming dictation GGUF model ready at {}",
        weights_path.display()
    );

    if minutes_core::dictation_transcribe::transcribe_plugin_present() {
        let mut cfg = Config::load();
        apply_dictation_transcribe_setup(&mut cfg, model.id);
        match cfg.save() {
            Ok(()) => eprintln!(
                "Set dictation.backend = \"transcribe\" and dictation.transcribe_model = \"{}\" in {} (meeting transcription settings unchanged).",
                model.id,
                Config::config_path().display()
            ),
            Err(e) => eprintln!(
                "(could not write config: {e}). Set dictation.backend = \"transcribe\" and dictation.transcribe_model = \"{}\" manually in {}",
                model.id,
                Config::config_path().display()
            ),
        }
    } else {
        #[cfg(feature = "engine-transcribe")]
        eprintln!(
            "Note: the transcribe plugin library ({}) is not installed beside this binary yet, so \
             your active dictation backend in {} was left unchanged.\n\
             Install the matching `minutes-transcribe-plugin-*` archive beside `minutes`, then \
             re-run `minutes setup --transcribe-dictation`.",
            minutes_core::transcribe_plugin::plugin_file_name(),
            Config::config_path().display()
        );
    }
    Ok(())
}

/// Absolute ceiling for any model download, used when the server declares no
/// length. Deliberately far above the largest thing we fetch, which is a
/// multi-gigabyte whisper model: the point is to bound a runaway response, not
/// to second-guess a legitimate one.
const MAX_DOWNLOAD_BYTES: u64 = 8 * 1024 * 1024 * 1024;
// clippy::assertions_on_constants fires on a runtime assert! comparing two
// compile-time constants; a const-block check reads the same and quiets it.
const _: () = assert!(MAX_DOWNLOAD_BYTES > 3 * 1024 * 1024 * 1024);

/// How many bytes a download is allowed to write.
///
/// A declared length is treated as a limit rather than a hint. Without one
/// there is nothing to bound the body, so the ceiling applies. A declared
/// length above the ceiling is not trusted either.
///
/// This exists because `std::io::copy`-shaped download loops read until EOF and
/// only check the length afterwards, so a response that never ends writes until
/// the disk is full. #1027 fixed the same shape in the Orukeet installer, which
/// inherited it from here; that one bounds to the exact manifest-declared size,
/// which this generic helper cannot do because it has no manifest.
fn download_byte_cap(content_length: Option<u64>) -> u64 {
    match content_length {
        Some(declared) if declared <= MAX_DOWNLOAD_BYTES => declared,
        _ => MAX_DOWNLOAD_BYTES,
    }
}

/// Download a file from a URL to a destination path, with progress reporting.
fn download_file(url: &str, dest: &std::path::Path) -> Result<()> {
    eprintln!("  From: {}", url);
    eprintln!("  To:   {}", dest.display());

    // Bound connecting and reading the response head, but not the body: a
    // model download legitimately takes minutes on a slow link, and a global
    // timeout would cancel it partway. The byte cap below is what bounds a
    // body that never ends.
    let agent = ureq::Agent::new_with_config(
        ureq::config::Config::builder()
            .timeout_connect(Some(Duration::from_secs(30)))
            .timeout_recv_response(Some(Duration::from_secs(60)))
            .tls_config(minutes_core::tls_roots::platform_tls_config())
            .build(),
    );
    let response = agent
        .get(url)
        .call()
        .map_err(|e| anyhow::anyhow!("download failed: {}. Check your internet connection.", e))?;

    let content_length = response
        .headers()
        .get("content-length")
        .and_then(|v| v.to_str().ok())
        .and_then(|v| v.parse::<u64>().ok());
    let cap = download_byte_cap(content_length);

    let mut reader = response.into_body().into_reader();
    let tmp_dest = dest.with_extension("partial");
    let mut file = std::fs::File::create(&tmp_dest)?;
    let mut downloaded: u64 = 0;
    let mut buf = vec![0u8; 64 * 1024];
    let mut last_report = std::time::Instant::now();

    loop {
        let n = std::io::Read::read(&mut reader, &mut buf)?;
        if n == 0 {
            break;
        }
        downloaded += n as u64;
        if downloaded > cap {
            drop(file);
            std::fs::remove_file(&tmp_dest).ok();
            anyhow::bail!(
                "download aborted: {} sent more than the {} bytes it declared. \
                 Nothing was saved.",
                url,
                cap
            );
        }
        std::io::Write::write_all(&mut file, &buf[..n])?;

        if last_report.elapsed().as_millis() > 500 {
            if let Some(total) = content_length {
                eprint!(
                    "\r  {:.0} / {:.0} MB ({:.0}%)",
                    downloaded as f64 / 1_048_576.0,
                    total as f64 / 1_048_576.0,
                    downloaded as f64 / total as f64 * 100.0
                );
            } else {
                eprint!("\r  {:.0} MB downloaded", downloaded as f64 / 1_048_576.0);
            }
            last_report = std::time::Instant::now();
        }
    }
    eprintln!();
    drop(file);

    // Rename from partial to final (atomic on most filesystems)
    std::fs::rename(&tmp_dest, dest).map_err(|e| {
        std::fs::remove_file(&tmp_dest).ok();
        anyhow::anyhow!("failed to save model: {}", e)
    })?;

    let size = std::fs::metadata(dest)?.len();
    eprintln!("  Done! Saved ({:.1} MB)", size as f64 / 1_048_576.0);

    Ok(())
}

#[derive(Debug, Clone, Serialize)]
struct QmdCollectionInfo {
    name: String,
    path: Option<PathBuf>,
}

#[derive(Debug, Clone, Serialize)]
struct QmdStatusReport {
    schema_version: u32,
    persistence_enabled: bool,
    cleanup_only: bool,
    cleanup_confirmed: bool,
    qmd_available: bool,
    output_dir: PathBuf,
    policy_mirror: PathBuf,
    target_collection: String,
    registered: bool,
    physically_registered: bool,
    attested: bool,
    matching_collections: Vec<QmdCollectionInfo>,
    unsafe_registrations: Vec<QmdCollectionInfo>,
    preserved_uninspectable_registrations: Vec<QmdCollectionInfo>,
    config_engine: String,
    config_collection: Option<String>,
}

fn parse_qmd_collection_names(stdout: &str) -> Result<Vec<String>> {
    let mut collections = Vec::new();
    let mut declared_count = None;
    let mut upstream_zero_found = false;
    let mut upstream_zero_hint = false;

    for line in stdout.lines() {
        let trimmed = line.trim();
        if !line.chars().next().is_some_and(char::is_whitespace) {
            if let Some((name, suffix)) = trimmed.split_once(" (qmd://") {
                if declared_count.is_none() || upstream_zero_found {
                    anyhow::bail!("QMD registry list output was malformed");
                }
                let name = name.trim();
                if name.is_empty() || !suffix.contains(')') {
                    anyhow::bail!("QMD registry list output was malformed");
                }
                collections.push(name.to_string());
                continue;
            }
        }
        if trimmed.is_empty() {
            continue;
        }
        if let Some(count) = trimmed
            .strip_prefix("Collections (")
            .and_then(|value| value.strip_suffix("):"))
            .and_then(|value| value.parse::<usize>().ok())
        {
            if declared_count.replace(count).is_some() {
                anyhow::bail!("QMD registry list output was malformed");
            }
            continue;
        }
        if line == "No collections" {
            if declared_count.replace(0).is_some() {
                anyhow::bail!("QMD registry list output was malformed");
            }
            continue;
        }
        if line == "No collections found." {
            if declared_count.replace(0).is_some() {
                anyhow::bail!("QMD registry list output was malformed");
            }
            upstream_zero_found = true;
            continue;
        }
        if line == "Run 'qmd collection add .' to create one." {
            if !upstream_zero_found || upstream_zero_hint {
                anyhow::bail!("QMD registry list output was malformed");
            }
            upstream_zero_hint = true;
            continue;
        }
        if line.chars().next().is_some_and(char::is_whitespace)
            && [
                "Pattern:",
                "Ignore:",
                "Files:",
                "Updated:",
                "Index:",
                "Description:",
            ]
            .iter()
            .any(|label| trimmed.starts_with(label))
            || (line.chars().next().is_some_and(char::is_whitespace) && trimmed == "[excluded]")
        {
            if declared_count.is_none() || declared_count == Some(0) {
                anyhow::bail!("QMD registry list output was malformed");
            }
            continue;
        }
        anyhow::bail!("QMD registry list output was malformed");
    }
    if declared_count.is_none()
        || declared_count.is_some_and(|count| count != collections.len())
        || upstream_zero_found != upstream_zero_hint
    {
        anyhow::bail!("QMD registry list output was malformed");
    }

    Ok(collections)
}

fn parse_qmd_collection_path(stdout: &str) -> Option<PathBuf> {
    minutes_core::knowledge::parse_qmd_collection_path(stdout)
}

fn normalize_path_for_compare(path: &Path) -> PathBuf {
    if path.exists() {
        std::fs::canonicalize(path).unwrap_or_else(|_| path.to_path_buf())
    } else {
        path.to_path_buf()
    }
}

fn remove_qmd_collection_confirmed(name: &str) -> Result<()> {
    let _ = std::process::Command::new("qmd")
        .args(["collection", "remove", name])
        .output();
    let confirmation = std::process::Command::new("qmd")
        .args(["collection", "show", name])
        .output()
        .map_err(|_| anyhow::anyhow!("QMD removal could not be confirmed"))?;
    let list = std::process::Command::new("qmd")
        .args(["collection", "list"])
        .output()
        .map_err(|_| anyhow::anyhow!("QMD removal could not be confirmed"))?;
    let absent_from_list = list.status.success()
        && parse_qmd_collection_names(&String::from_utf8_lossy(&list.stdout))
            .is_ok_and(|names| !names.iter().any(|candidate| candidate == name));
    if confirmation.status.success() || !absent_from_list {
        anyhow::bail!("QMD removal could not be confirmed");
    }
    Ok(())
}

fn qmd_status_report(
    collection: &str,
    config: &Config,
    cleanup_owned: bool,
) -> Result<QmdStatusReport> {
    let remediate_owned = cleanup_owned;
    let _lock = minutes_core::knowledge::acquire_qmd_policy_lock()
        .map_err(|_| anyhow::anyhow!("QMD policy lock failed"))?;
    let output_dir = normalize_path_for_compare(&config.output_dir);
    let policy_mirror =
        normalize_path_for_compare(&minutes_core::knowledge::qmd_policy_mirror_path());
    let output = match std::process::Command::new("qmd")
        .args(["collection", "list"])
        .output()
    {
        Ok(output) => output,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
            return Ok(QmdStatusReport {
                schema_version: 2,
                persistence_enabled: false,
                cleanup_only: true,
                cleanup_confirmed: false,
                qmd_available: false,
                output_dir,
                policy_mirror,
                target_collection: collection.to_string(),
                registered: false,
                physically_registered: false,
                attested: false,
                matching_collections: Vec::new(),
                unsafe_registrations: Vec::new(),
                preserved_uninspectable_registrations: Vec::new(),
                config_engine: config.search.engine.clone(),
                config_collection: config.search.qmd_collection.clone(),
            });
        }
        Err(error) => return Err(error.into()),
    };

    if !output.status.success() {
        anyhow::bail!("QMD registry could not be safely listed");
    }

    let stdout = String::from_utf8_lossy(&output.stdout);
    let mut matching_collections = Vec::new();
    let mut unsafe_registrations = Vec::new();
    let mut preserved_uninspectable_registrations = Vec::new();
    for candidate_name in parse_qmd_collection_names(&stdout)? {
        let show_output = match std::process::Command::new("qmd")
            .args(["collection", "show", &candidate_name])
            .output()
        {
            Ok(output) => output,
            Err(_) => {
                let candidate = QmdCollectionInfo {
                    name: candidate_name,
                    path: None,
                };
                if remediate_owned && candidate.name == collection {
                    remove_qmd_collection_confirmed(&candidate.name)?;
                    unsafe_registrations.push(candidate);
                } else {
                    preserved_uninspectable_registrations.push(candidate);
                }
                continue;
            }
        };
        if !show_output.status.success() {
            let candidate = QmdCollectionInfo {
                name: candidate_name,
                path: None,
            };
            if remediate_owned && candidate.name == collection {
                remove_qmd_collection_confirmed(&candidate.name)?;
                unsafe_registrations.push(candidate);
            } else {
                preserved_uninspectable_registrations.push(candidate);
            }
            continue;
        }

        let show_stdout = String::from_utf8_lossy(&show_output.stdout);
        let Some(path) = parse_qmd_collection_path(&show_stdout) else {
            let candidate = QmdCollectionInfo {
                name: candidate_name,
                path: None,
            };
            if remediate_owned && candidate.name == collection {
                remove_qmd_collection_confirmed(&candidate.name)?;
                unsafe_registrations.push(candidate);
            } else {
                preserved_uninspectable_registrations.push(candidate);
            }
            continue;
        };
        let candidate = QmdCollectionInfo {
            name: candidate_name,
            path: Some(path),
        };
        let candidate_path = candidate.path.as_deref().expect("known QMD path");
        if minutes_core::knowledge::qmd_path_is_exact_policy_mirror(candidate_path) {
            matching_collections.push(candidate);
        } else if remediate_owned
            && (minutes_core::knowledge::qmd_path_is_provable_raw_alias(candidate_path, config)
                || candidate.name == collection)
        {
            remove_qmd_collection_confirmed(&candidate.name)?;
            unsafe_registrations.push(candidate);
        } else if minutes_core::knowledge::qmd_path_is_uninspectable(candidate_path) {
            preserved_uninspectable_registrations.push(candidate);
        }
    }
    let mut retained_safe = Vec::new();
    for candidate in matching_collections {
        if !remediate_owned {
            retained_safe.push(candidate);
        } else {
            remove_qmd_collection_confirmed(&candidate.name)?;
            unsafe_registrations.push(candidate);
        }
    }
    if remediate_owned
        && !preserved_uninspectable_registrations.is_empty()
        && !unsafe_registrations
            .iter()
            .any(|candidate| candidate.name == collection)
    {
        remove_qmd_collection_confirmed(collection)?;
    }
    let matching_collections = retained_safe;
    let physically_registered = matching_collections
        .iter()
        .any(|candidate| candidate.name == collection);
    let attested = preserved_uninspectable_registrations.is_empty();
    let registered = physically_registered && attested;

    Ok(QmdStatusReport {
        schema_version: 2,
        persistence_enabled: false,
        cleanup_only: true,
        cleanup_confirmed: false,
        qmd_available: true,
        output_dir,
        policy_mirror,
        target_collection: collection.to_string(),
        registered,
        physically_registered,
        attested,
        matching_collections,
        unsafe_registrations,
        preserved_uninspectable_registrations,
        config_engine: config.search.engine.clone(),
        config_collection: config.search.qmd_collection.clone(),
    })
}

fn qmd_cleanup_status_report(collection: &str, config: &Config) -> Result<QmdStatusReport> {
    config.ensure_dirs()?;
    let persistent_cleanup =
        minutes_core::knowledge::ensure_qmd_persistence_disabled_status(config);
    // The configured/persisted target is retracted by the core transaction.
    // Audit the explicitly requested legacy name as well, removing it if it
    // was created by an older CLI configuration.
    let mut report = qmd_status_report(collection, config, true)?;
    let mirror_absent = matches!(
        std::fs::symlink_metadata(&report.policy_mirror),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound
    );
    // `qmd_available` is deliberately NOT required here. When the registry
    // never answered there is nothing that could serve a stale registration,
    // so demanding an inspection that cannot happen left users who never opted
    // into QMD permanently blocked, with the remediation we printed failing for
    // the same reason (#788).
    //
    // `registration_evidence` is required to be false alongside it, and comes
    // from the same snapshot agent readiness uses. Without that this reports a
    // confirmed cleanup on a machine whose ownership marker readiness is still
    // blocking on, which tells the user their remediation worked while they
    // stay blocked. The retraction itself still has to succeed, and every other
    // condition below still applies.
    report.cleanup_confirmed = (persistent_cleanup.confirmed
        || (persistent_cleanup.registry_never_answered
            && !persistent_cleanup.registration_evidence))
        && !report.registered
        && !report.physically_registered
        && report.matching_collections.is_empty()
        && !report
            .preserved_uninspectable_registrations
            .iter()
            .any(|candidate| candidate.name == collection)
        && mirror_absent;
    Ok(report)
}

fn cmd_qmd(action: &str, collection: &str) -> Result<()> {
    if !minutes_core::knowledge::qmd_collection_name_is_valid(collection) {
        anyhow::bail!("QMD collection target is invalid");
    }
    // QMD is a persistent derivative trust boundary. Never inherit main's
    // compatibility fallback when an authoritative config exists but is
    // malformed or unreadable.
    let config = Config::load_strict().map_err(anyhow::Error::msg)?;
    match action {
        "status" | "cleanup" => {
            let report = qmd_cleanup_status_report(collection, &config)?;
            eprintln!(
                "Persistent QMD indexing is disabled; Minutes search uses a process-private live projection."
            );
            if report.cleanup_confirmed && !report.qmd_available {
                // Confirmed by absence, not by inspection: say so rather than
                // implying we read the registry.
                eprintln!(
                    "No Minutes-owned QMD registration or policy mirror is present, and the qmd registry could not be reached. There is nothing to clean up."
                );
            } else if report.cleanup_confirmed {
                eprintln!("Legacy Minutes-owned QMD registration and mirror cleanup is confirmed.");
            } else if !report.qmd_available {
                eprintln!(
                    "Legacy QMD registry cleanup could not be attested because qmd is unavailable."
                );
            } else {
                eprintln!("Legacy Minutes-owned QMD cleanup could not be fully confirmed.");
            }
            if !report.unsafe_registrations.is_empty() {
                eprintln!(
                    "Remediation removed legacy Minutes-owned registration(s): {}.",
                    report
                        .unsafe_registrations
                        .iter()
                        .map(|candidate| candidate.name.as_str())
                        .collect::<Vec<_>>()
                        .join(", ")
                );
            }
            if !report.preserved_uninspectable_registrations.is_empty() {
                eprintln!(
                    "WARNING: unrelated uninspectable QMD collection(s) were preserved: {}.",
                    report
                        .preserved_uninspectable_registrations
                        .iter()
                        .map(|candidate| candidate.name.as_str())
                        .collect::<Vec<_>>()
                        .join(", ")
                );
            }

            if report.config_engine == "qmd" || report.config_collection.is_some() {
                eprintln!(
                    "Legacy QMD search configuration is ignored and may be removed from config.toml."
                );
            }

            println!("{}", serde_json::to_string_pretty(&report)?);
            if action == "cleanup" && !report.cleanup_confirmed {
                anyhow::bail!(
                    "Persistent QMD indexing is disabled, but legacy cleanup could not be fully confirmed"
                );
            }
        }
        "register" => {
            let report = qmd_cleanup_status_report(collection, &config)?;
            if !report.cleanup_confirmed {
                anyhow::bail!(
                    "{}; legacy cleanup could not be fully confirmed",
                    minutes_core::knowledge::QMD_PERSISTENCE_DISABLED_REASON
                );
            }
            anyhow::bail!(
                "{}",
                minutes_core::knowledge::QMD_PERSISTENCE_DISABLED_REASON
            );
        }
        _ => anyhow::bail!("Unknown qmd action: {}. Use status or cleanup.", action),
    }

    Ok(())
}

#[cfg(target_os = "macos")]
fn cmd_service(action: &str) -> Result<()> {
    let minutes_bin = std::env::current_exe().unwrap_or_else(|_| PathBuf::from("minutes"));
    let home = dirs::home_dir().unwrap_or_default();
    let log_dir = minutes_core::logging::log_dir();
    let agents_dir = home.join("Library/LaunchAgents");
    let bin_str = minutes_bin.display().to_string();
    let home_str = home.display().to_string();
    let log_dir_str = log_dir.display().to_string();
    let path_env = format!(
        "{h}/.local/bin:{h}/.cargo/bin:/opt/homebrew/bin:/usr/local/bin:/usr/bin:/bin",
        h = home_str
    );

    // (label, plist_xml)
    let agents: Vec<(&str, String)> = vec![
        (
            "dev.getminutes.watcher",
            format!(
                r#"<?xml version="1.0" encoding="UTF-8"?>
<!DOCTYPE plist PUBLIC "-//Apple//DTD PLIST 1.0//EN" "http://www.apple.com/DTDs/PropertyList-1.0.dtd">
<plist version="1.0">
<dict>
    <key>Label</key>
    <string>dev.getminutes.watcher</string>
    <key>ProgramArguments</key>
    <array>
        <string>{bin}</string>
        <string>watch</string>
    </array>
    <key>WorkingDirectory</key>
    <string>{home}</string>
    <key>EnvironmentVariables</key>
    <dict>
        <key>HOME</key>
        <string>{home}</string>
        <key>PATH</key>
        <string>{path}</string>
    </dict>
    <key>StandardOutPath</key>
    <string>{logs}/watcher.log</string>
    <key>StandardErrorPath</key>
    <string>{logs}/watcher.log</string>
    <key>RunAtLoad</key>
    <true/>
    <key>KeepAlive</key>
    <dict>
        <key>SuccessfulExit</key>
        <false/>
    </dict>
    <key>Nice</key>
    <integer>5</integer>
    <key>ThrottleInterval</key>
    <integer>10</integer>
</dict>
</plist>"#,
                bin = bin_str,
                home = home_str,
                path = path_env,
                logs = log_dir_str,
            ),
        ),
        (
            "dev.getminutes.weekly-summary",
            format!(
                r#"<?xml version="1.0" encoding="UTF-8"?>
<!DOCTYPE plist PUBLIC "-//Apple//DTD PLIST 1.0//EN" "http://www.apple.com/DTDs/PropertyList-1.0.dtd">
<plist version="1.0">
<dict>
    <key>Label</key>
    <string>dev.getminutes.weekly-summary</string>
    <key>ProgramArguments</key>
    <array>
        <string>{bin}</string>
        <string>automate</string>
        <string>weekly-summary</string>
        <string>--json</string>
    </array>
    <key>WorkingDirectory</key>
    <string>{home}</string>
    <key>EnvironmentVariables</key>
    <dict>
        <key>HOME</key>
        <string>{home}</string>
        <key>PATH</key>
        <string>{path}</string>
    </dict>
    <key>StandardOutPath</key>
    <string>{logs}/weekly-summary.log</string>
    <key>StandardErrorPath</key>
    <string>{logs}/weekly-summary.log</string>
    <key>StartCalendarInterval</key>
    <dict>
        <key>Weekday</key>
        <integer>0</integer>
        <key>Hour</key>
        <integer>19</integer>
        <key>Minute</key>
        <integer>0</integer>
    </dict>
    <key>Nice</key>
    <integer>10</integer>
</dict>
</plist>"#,
                bin = bin_str,
                home = home_str,
                path = path_env,
                logs = log_dir_str,
            ),
        ),
        (
            "dev.getminutes.proactive-context",
            format!(
                r#"<?xml version="1.0" encoding="UTF-8"?>
<!DOCTYPE plist PUBLIC "-//Apple//DTD PLIST 1.0//EN" "http://www.apple.com/DTDs/PropertyList-1.0.dtd">
<plist version="1.0">
<dict>
    <key>Label</key>
    <string>dev.getminutes.proactive-context</string>
    <key>ProgramArguments</key>
    <array>
        <string>{bin}</string>
        <string>automate</string>
        <string>proactive-context</string>
        <string>--json</string>
    </array>
    <key>WorkingDirectory</key>
    <string>{home}</string>
    <key>EnvironmentVariables</key>
    <dict>
        <key>HOME</key>
        <string>{home}</string>
        <key>PATH</key>
        <string>{path}</string>
    </dict>
    <key>StandardOutPath</key>
    <string>{logs}/proactive-context.log</string>
    <key>StandardErrorPath</key>
    <string>{logs}/proactive-context.log</string>
    <key>StartCalendarInterval</key>
    <dict>
        <key>Hour</key>
        <integer>8</integer>
        <key>Minute</key>
        <integer>0</integer>
    </dict>
    <key>Nice</key>
    <integer>10</integer>
</dict>
</plist>"#,
                bin = bin_str,
                home = home_str,
                path = path_env,
                logs = log_dir_str,
            ),
        ),
    ];

    match action {
        "install" => {
            std::fs::create_dir_all(&log_dir)?;
            std::fs::create_dir_all(&agents_dir)?;

            // Remove legacy weekly-lint if present (replaced by weekly-summary)
            let legacy = agents_dir.join("dev.getminutes.weekly-lint.plist");
            if legacy.exists() {
                let _ = std::process::Command::new("launchctl")
                    .args(["unload", &legacy.to_string_lossy()])
                    .status();
                let _ = std::fs::remove_file(&legacy);
                eprintln!(
                    "Removed legacy dev.getminutes.weekly-lint (replaced by weekly-summary)."
                );
            }

            for (label, plist) in &agents {
                let dest = agents_dir.join(format!("{}.plist", label));
                let was_loaded = dest.exists()
                    && std::process::Command::new("launchctl")
                        .args(["list", label])
                        .output()
                        .map(|o| o.status.success())
                        .unwrap_or(false);

                if was_loaded {
                    let _ = std::process::Command::new("launchctl")
                        .args(["unload", &dest.to_string_lossy()])
                        .status();
                }

                std::fs::write(&dest, plist)?;

                let status = std::process::Command::new("launchctl")
                    .args(["load", "-w", &dest.to_string_lossy()])
                    .status()?;

                let verb = if was_loaded { "reloaded" } else { "installed" };
                if status.success() {
                    eprintln!("  {} {}", verb, label);
                } else {
                    eprintln!("  FAILED {}", label);
                }
            }

            eprintln!();
            eprintln!("All services installed.");
            eprintln!("  Binary: {}", minutes_bin.display());
            eprintln!("  Logs:   {}", log_dir.display());
            eprintln!("  Watcher auto-starts on login; weekly-summary runs Sundays 7pm;");
            eprintln!("  proactive-context runs daily at 8am.");
        }
        "uninstall" => {
            let mut removed = 0;
            for (label, _) in &agents {
                let dest = agents_dir.join(format!("{}.plist", label));
                if dest.exists() {
                    let _ = std::process::Command::new("launchctl")
                        .args(["unload", &dest.to_string_lossy()])
                        .status();
                    std::fs::remove_file(&dest)?;
                    eprintln!("  removed {}", label);
                    removed += 1;
                }
            }
            if removed == 0 {
                eprintln!("No services installed.");
            } else {
                eprintln!("Uninstalled {} service(s).", removed);
            }
        }
        "restart" => {
            let uid = unsafe { libc::getuid() };
            for (label, _) in &agents {
                let dest = agents_dir.join(format!("{}.plist", label));
                if !dest.exists() {
                    continue;
                }
                let target = format!("gui/{}/{}", uid, label);
                let kicked = std::process::Command::new("launchctl")
                    .args(["kickstart", "-k", &target])
                    .status()
                    .map(|s| s.success())
                    .unwrap_or(false);
                if !kicked {
                    let _ = std::process::Command::new("launchctl")
                        .args(["unload", &dest.to_string_lossy()])
                        .status();
                    let _ = std::process::Command::new("launchctl")
                        .args(["load", "-w", &dest.to_string_lossy()])
                        .status();
                }
                eprintln!("  restarted {}", label);
            }
        }
        "status" => {
            for (label, _) in &agents {
                let output = std::process::Command::new("launchctl")
                    .args(["list", label])
                    .output();
                match output {
                    Ok(o) if o.status.success() => {
                        let stdout = String::from_utf8_lossy(&o.stdout);
                        let pid = stdout
                            .lines()
                            .find(|l| l.contains("PID"))
                            .map(|l| l.trim().to_string())
                            .unwrap_or_default();
                        eprintln!("  running  {}  {}", label, pid);
                    }
                    _ => {
                        let dest = agents_dir.join(format!("{}.plist", label));
                        if dest.exists() {
                            eprintln!(
                                "  stopped  {}  (plist exists, try: minutes service install)",
                                label
                            );
                        } else {
                            eprintln!("  missing  {}", label);
                        }
                    }
                }
            }
        }
        _ => anyhow::bail!(
            "Unknown action: {}. Use install, uninstall, restart, or status.",
            action
        ),
    }
    Ok(())
}

#[cfg(target_os = "linux")]
fn cmd_service_linux(action: &str) -> Result<()> {
    let minutes_bin = std::env::current_exe().unwrap_or_else(|_| PathBuf::from("minutes"));
    let home = dirs::home_dir().unwrap_or_default();
    let bin_str = minutes_bin.display().to_string();
    let home_str = home.display().to_string();
    let systemd_dir = home.join(".config/systemd/user");
    let path_env = format!(
        "{h}/.local/bin:{h}/.cargo/bin:/usr/local/bin:/usr/bin:/bin",
        h = home_str
    );

    // (unit_name, unit_content, optional timer_content)
    let units: Vec<(&str, String, Option<String>)> = vec![
        (
            "minutes-watcher",
            format!(
                "[Unit]\nDescription=Minutes voice memo watcher\n\n[Service]\nType=simple\nExecStart={bin} watch\nRestart=on-failure\nRestartSec=10\nNice=5\nEnvironment=PATH={path}\n\n[Install]\nWantedBy=default.target\n",
                bin = bin_str, path = path_env
            ),
            None,
        ),
        (
            "minutes-weekly-summary",
            format!(
                "[Unit]\nDescription=Minutes weekly summary\n\n[Service]\nType=oneshot\nExecStart={bin} automate weekly-summary --json\nEnvironment=PATH={path}\n",
                bin = bin_str, path = path_env
            ),
            Some("[Unit]\nDescription=Minutes weekly summary timer\n\n[Timer]\nOnCalendar=Sun 19:00\nPersistent=true\n\n[Install]\nWantedBy=timers.target\n".to_string()),
        ),
        (
            "minutes-proactive-context",
            format!(
                "[Unit]\nDescription=Minutes proactive context\n\n[Service]\nType=oneshot\nExecStart={bin} automate proactive-context --json\nEnvironment=PATH={path}\n",
                bin = bin_str, path = path_env
            ),
            Some("[Unit]\nDescription=Minutes proactive context timer\n\n[Timer]\nOnCalendar=*-*-* 08:00\nPersistent=true\n\n[Install]\nWantedBy=timers.target\n".to_string()),
        ),
    ];

    match action {
        "install" => {
            std::fs::create_dir_all(&systemd_dir)?;

            for (name, service, timer) in &units {
                let svc_path = systemd_dir.join(format!("{}.service", name));
                std::fs::write(&svc_path, service)?;
                eprintln!("  wrote {}.service", name);

                if let Some(timer_content) = timer {
                    let timer_path = systemd_dir.join(format!("{}.timer", name));
                    std::fs::write(&timer_path, timer_content)?;
                    eprintln!("  wrote {}.timer", name);
                }
            }

            let _ = std::process::Command::new("systemctl")
                .args(["--user", "daemon-reload"])
                .status();

            for (name, _, timer) in &units {
                let target = if timer.is_some() {
                    format!("{}.timer", name)
                } else {
                    format!("{}.service", name)
                };
                let _ = std::process::Command::new("systemctl")
                    .args(["--user", "enable", "--now", &target])
                    .status();
                eprintln!("  enabled {}", target);
            }

            eprintln!();
            eprintln!("All services installed.");
            eprintln!("  Binary: {}", minutes_bin.display());
            eprintln!("  Units:  {}", systemd_dir.display());
        }
        "uninstall" => {
            for (name, _, timer) in &units {
                let targets: Vec<String> = if timer.is_some() {
                    vec![format!("{}.timer", name), format!("{}.service", name)]
                } else {
                    vec![format!("{}.service", name)]
                };
                for t in &targets {
                    let path = systemd_dir.join(t);
                    if path.exists() {
                        let _ = std::process::Command::new("systemctl")
                            .args(["--user", "disable", "--now", t])
                            .status();
                        std::fs::remove_file(&path)?;
                        eprintln!("  removed {}", t);
                    }
                }
            }
            let _ = std::process::Command::new("systemctl")
                .args(["--user", "daemon-reload"])
                .status();
        }
        "restart" => {
            for (name, _, timer) in &units {
                let target = if timer.is_some() {
                    format!("{}.timer", name)
                } else {
                    format!("{}.service", name)
                };
                let _ = std::process::Command::new("systemctl")
                    .args(["--user", "restart", &target])
                    .status();
                eprintln!("  restarted {}", target);
            }
        }
        "status" => {
            for (name, _, timer) in &units {
                let target = if timer.is_some() {
                    format!("{}.timer", name)
                } else {
                    format!("{}.service", name)
                };
                let output = std::process::Command::new("systemctl")
                    .args(["--user", "is-active", &target])
                    .output();
                let state = match output {
                    Ok(o) => String::from_utf8_lossy(&o.stdout).trim().to_string(),
                    Err(_) => "unknown".to_string(),
                };
                eprintln!("  {}  {}", state, target);
            }
        }
        _ => anyhow::bail!(
            "Unknown action: {}. Use install, uninstall, restart, or status.",
            action
        ),
    }
    Ok(())
}

fn cmd_logs(errors: bool, lines: usize) -> Result<()> {
    if !assistant_policy_allows_restricted_content() {
        anyhow::bail!("local logs are unavailable under the active assistant policy");
    }
    let log_path = minutes_core::logging::log_path();
    if !log_path.exists() {
        eprintln!("No log file found at {}", log_path.display());
        return Ok(());
    }

    let content = std::fs::read_to_string(&log_path)?;
    let all_lines: Vec<&str> = content.lines().collect();

    let filtered: Vec<&&str> = if errors {
        all_lines
            .iter()
            .filter(|line| line.contains("\"level\":\"error\"") || line.contains("ERROR"))
            .collect()
    } else {
        all_lines.iter().collect()
    };

    let start = if filtered.len() > lines {
        filtered.len() - lines
    } else {
        0
    };

    for line in &filtered[start..] {
        println!("{}", line);
    }

    Ok(())
}

#[cfg(all(test, feature = "voice-live"))]
mod input_meter_tests {
    use super::input_meter;

    fn bars(rms: f32) -> usize {
        input_meter(rms).chars().filter(|c| *c == '=').count()
    }

    #[test]
    fn silence_reads_as_quiet_and_shows_nothing() {
        let quiet = input_meter(0.0);
        assert_eq!(bars(0.0), 0);
        assert!(quiet.contains("quiet"), "{quiet}");
    }

    #[test]
    fn ordinary_speech_moves_the_meter_well_off_the_floor() {
        // Conversational speech sits far below full scale. A meter that barely
        // twitches at these levels answers the wrong question, since the point
        // is telling a live microphone from a dead one.
        assert!(bars(0.02) >= 4, "quiet speech showed {} bars", bars(0.02));
        assert!(bars(0.05) >= 8, "normal speech showed {} bars", bars(0.05));
        assert!(bars(0.2) >= 15, "loud speech showed {} bars", bars(0.2));
    }

    #[test]
    fn it_never_overflows_or_goes_backwards() {
        assert_eq!(bars(1.0), 20);
        assert_eq!(bars(5.0), 20, "clamped above full scale");
        assert_eq!(bars(-1.0), 0, "clamped below zero");
        let mut last = 0;
        for step in 0..=40 {
            let now = bars(step as f32 / 40.0);
            assert!(now >= last, "meter went backwards at {step}");
            last = now;
        }
    }

    #[test]
    fn the_bar_is_a_fixed_width_so_redrawing_leaves_no_debris() {
        for rms in [0.0f32, 0.01, 0.3, 1.0] {
            let drawn = input_meter(rms);
            let inside = drawn.chars().filter(|c| *c == '=' || *c == ' ').count();
            // The trailing word only appears at silence, so measure the bracket.
            let bracketed = drawn.split(']').next().unwrap_or_default().len() - 1;
            assert_eq!(bracketed, 20, "{drawn}");
            assert!(inside >= 20);
            assert!(
                drawn.len() <= super::METER_LINE_WIDTH,
                "{drawn} exceeds the wipe width"
            );
        }
    }
}

#[cfg(test)]
#[allow(clippy::items_after_test_module)]
mod tests {

    /// Issue #884: debug clap parsing once exhausted a Windows test thread's
    /// stack. Parser tests still use the larger stack in `parse_cli`.
    /// This 256-byte budget keeps large enum payloads boxed. Debug parser stack
    /// use also depends on clap's generated code and the compiler.
    #[test]
    fn commands_enum_stays_within_its_size_budget() {
        let size = std::mem::size_of::<Commands>();
        assert!(
            size <= 256,
            "Commands grew to {size} bytes — box the large variant payloads instead of letting the clap enum grow (see #884)"
        );
    }

    #[test]
    fn only_a_person_can_change_the_saved_speech_model() {
        assert!(setup_selects_model(true, false, false));
        // Old Claude Desktop extensions ran `setup --model tiny` as an assistant.
        assert!(!setup_selects_model(true, false, true));
        assert!(!setup_selects_model(true, true, false));
        assert!(!setup_selects_model(false, false, false));
    }

    #[test]
    fn dictation_transcribe_setup_preserves_meeting_transcription_settings() {
        let mut cfg = Config::default();
        cfg.transcription.engine = "whisper".to_string();
        cfg.transcription.transcribe_model = "parakeet-tdt-0.6b-v3-q8_0".to_string();
        cfg.dictation.backend = "auto".to_string();
        cfg.dictation.auto_engine_migrated = false;

        apply_dictation_transcribe_setup(
            &mut cfg,
            minutes_core::transcribe_engine::DEFAULT_DICTATION_STREAM_MODEL_ID,
        );

        assert_eq!(cfg.dictation.backend, "transcribe");
        assert_eq!(
            cfg.dictation.transcribe_model,
            minutes_core::transcribe_engine::DEFAULT_DICTATION_STREAM_MODEL_ID
        );
        assert!(cfg.dictation.auto_engine_migrated);
        assert_eq!(cfg.transcription.engine, "whisper");
        assert_eq!(
            cfg.transcription.transcribe_model,
            "parakeet-tdt-0.6b-v3-q8_0"
        );
    }

    #[test]
    fn tinyasr_setup_preserves_dictation_settings() {
        let mut cfg = Config::default();
        cfg.transcription.engine = "whisper".to_string();
        cfg.dictation.backend = "transcribe".to_string();
        cfg.dictation.transcribe_model = "parakeet-unified-en-0.6b-q8_0".to_string();

        apply_tinyasr_setup(&mut cfg, "ja");

        assert_eq!(cfg.transcription.engine, "tinyasr");
        assert_eq!(cfg.transcription.tinyasr_pack, "ja");
        assert_eq!(cfg.dictation.backend, "transcribe");
        assert_eq!(
            cfg.dictation.transcribe_model,
            "parakeet-unified-en-0.6b-q8_0"
        );
    }

    #[test]
    fn terminal_logs_default_to_warnings_while_piped_logs_keep_info() {
        assert_eq!(default_app_log_level(false, true), "warn");
        assert_eq!(default_app_log_level(false, false), "info");
        assert_eq!(default_app_log_level(true, true), "debug");
        assert_eq!(default_app_log_level(true, false), "debug");
    }

    #[test]
    fn transcript_follow_cli_parsing_and_format_defaults() {
        let cli = parse_cli(["minutes", "transcript"]).unwrap();
        match cli.command {
            Commands::Transcript { follow, format, .. } => {
                assert!(!follow);
                assert_eq!(
                    transcript_follow::effective_transcript_format(format.as_deref(), follow),
                    "json"
                );
            }
            _ => panic!("expected Transcript command"),
        }

        let cli = parse_cli(["minutes", "transcript", "--follow"]).unwrap();
        match cli.command {
            Commands::Transcript { follow, format, .. } => {
                assert!(follow);
                assert_eq!(
                    transcript_follow::effective_transcript_format(format.as_deref(), follow),
                    "text"
                );
            }
            _ => panic!("expected Transcript command"),
        }

        let cli = parse_cli(["minutes", "transcript", "-f", "--format", "json"]).unwrap();
        match cli.command {
            Commands::Transcript { follow, format, .. } => {
                assert!(follow);
                assert_eq!(
                    transcript_follow::effective_transcript_format(format.as_deref(), follow),
                    "json"
                );
            }
            _ => panic!("expected Transcript command"),
        }
    }

    #[test]
    fn room_cli_parsing_handles_defaults_and_flags() {
        let cli = parse_cli(["minutes", "room"]).unwrap();
        match cli.command {
            Commands::Room(args) => {
                assert_eq!(args.host, "auto");
                assert_eq!(args.label, "meeting");
                assert!(!args.no_agent);
                assert!(!args.doc);
                assert!(args.doc_session.is_none());
                assert!(!args.prep);
                assert!(args.prep_topic.is_none());
                assert!(args.prep_person.is_none());
                assert!(!args.print_resume_rule);
                assert!(!args.print_path);
                assert!(!args.dry_run);
            }
            _ => panic!("expected Room command"),
        }

        let cli = parse_cli(["minutes", "room", "--print-path"]).unwrap();
        match cli.command {
            Commands::Room(args) => assert!(args.print_path),
            _ => panic!("expected Room command"),
        }
        assert!(parse_cli(["minutes", "room", "--print-path", "--cwd", "/tmp"]).is_err());

        let cli = parse_cli([
            "minutes",
            "room",
            "--host",
            "plain",
            "--agent",
            "codex",
            "--no-agent",
        ])
        .unwrap();
        match cli.command {
            Commands::Room(args) => {
                assert_eq!(args.host, "plain");
                assert_eq!(
                    room::HostSelection::parse(&args.host).unwrap(),
                    room::HostSelection::Plain
                );
                assert_eq!(args.agent.as_deref(), Some("codex"));
            }
            _ => panic!("expected Room command"),
        }
        assert!(parse_cli(["minutes", "room", "--host", "tmux"]).is_err());
        assert!(parse_cli(["minutes", "room", "--mode", "invalid"]).is_err());
        assert!(parse_cli(["minutes", "room", "--allow-network"]).is_err());
        assert!(parse_cli(["minutes", "room", "--scoped", "--cwd", "/tmp"]).is_err());
        assert!(parse_cli(["minutes", "room", "--allow-env", "HTTPS_PROXY"]).is_err());

        let scoped_cli = parse_cli([
            "minutes",
            "room",
            "--mode",
            "prep",
            "--scoped",
            "--allow-network",
            "--scope-person",
            "Sarah",
            "--scope-meeting",
            "pricing",
            "--max-meetings",
            "10",
            "--allow-env",
            "HTTPS_PROXY",
            "--allow-env",
            "AWS_REGION",
            "--print-profile",
            "--agent",
            "codex",
        ])
        .unwrap();
        match scoped_cli.command {
            Commands::Room(args) => {
                assert_eq!(args.mode, "prep");
                assert!(args.scoped);
                assert!(args.allow_network);
                assert_eq!(args.scope_person.as_deref(), Some("Sarah"));
                assert_eq!(args.scope_meeting.as_deref(), Some("pricing"));
                assert_eq!(args.max_meetings, 10);
                assert_eq!(args.allow_env, ["HTTPS_PROXY", "AWS_REGION"]);
                assert!(args.print_profile);
                assert_eq!(args.agent.as_deref(), Some("codex"));
            }
            _ => panic!("expected Room command"),
        }

        let cli = parse_cli([
            "minutes",
            "room",
            "--host",
            "rex",
            "--rex-session",
            "session:abc",
            "--label",
            "standup",
            "--agent",
            "claude --model sonnet",
            "--doc",
            "--doc-session",
            "capture-7",
            "--prep-topic",
            "pricing",
            "--prep-person",
            "Sarah",
            "--dry-run",
            "--json",
        ])
        .unwrap();
        match cli.command {
            Commands::Room(args) => {
                assert_eq!(args.host, "rex");
                assert_eq!(args.rex_session.as_deref(), Some("session:abc"));
                assert_eq!(args.label, "standup");
                assert_eq!(args.agent.as_deref(), Some("claude --model sonnet"));
                assert!(args.doc);
                assert_eq!(args.doc_session.as_deref(), Some("capture-7"));
                assert_eq!(args.prep_topic.as_deref(), Some("pricing"));
                assert_eq!(args.prep_person.as_deref(), Some("Sarah"));
                assert!(args.dry_run);
                assert!(args.json);
            }
            _ => panic!("expected Room command"),
        }
    }

    #[test]
    fn room_corrections_cli_parsing() {
        let cli = parse_cli(["minutes", "room", "corrections", "list"]).unwrap();
        match cli.command {
            Commands::Room(args) => assert_eq!(
                args.action,
                Some(RoomCliAction::Corrections {
                    action: room::CorrectionsAction::List { json: false }
                })
            ),
            _ => panic!("expected Room command"),
        }
        let cli = parse_cli(["minutes", "room", "corrections", "confirm", "c1", "--json"]).unwrap();
        match cli.command {
            Commands::Room(args) => assert_eq!(
                args.action,
                Some(RoomCliAction::Corrections {
                    action: room::CorrectionsAction::Confirm {
                        id: "c1".into(),
                        json: true
                    }
                })
            ),
            _ => panic!("expected Room command"),
        }
        let cli = parse_cli(["minutes", "room", "corrections", "dismiss", "c2"]).unwrap();
        match cli.command {
            Commands::Room(args) => assert!(matches!(
                args.action,
                Some(RoomCliAction::Corrections {
                    action: room::CorrectionsAction::Dismiss { .. }
                })
            )),
            _ => panic!("expected Room command"),
        }
        // Plain `minutes room` still launches; ids are required; launcher
        // flags do not mix with the corrections subcommand.
        match parse_cli(["minutes", "room", "--agent", "codex"])
            .unwrap()
            .command
        {
            Commands::Room(args) => assert!(args.action.is_none()),
            _ => panic!("expected Room command"),
        }
        assert!(parse_cli(["minutes", "room", "corrections", "confirm"]).is_err());
        assert!(parse_cli(["minutes", "room", "corrections"]).is_err());
        assert!(parse_cli(["minutes", "room", "--dry-run", "corrections", "list"]).is_err());
    }

    #[test]
    fn clip_cli_parsing_accepts_ranges_or_start_end() {
        let cli = parse_cli(["minutes", "clip", "pricing-sync", "01:25-01:45"]).unwrap();
        match cli.command {
            Commands::Clip(args) => {
                assert_eq!(args.target, "pricing-sync");
                assert_eq!(args.range.as_deref(), Some("01:25-01:45"));
                assert!(args.out.is_none());
                assert!(!args.json);
            }
            _ => panic!("expected Clip command"),
        }
        let cli = parse_cli([
            "minutes",
            "clip",
            "a.wav",
            "--start",
            "85",
            "--end",
            "105",
            "--out",
            "/tmp/c.wav",
            "--json",
        ])
        .unwrap();
        match cli.command {
            Commands::Clip(args) => {
                assert!(args.range.is_none());
                assert_eq!(args.start.as_deref(), Some("85"));
                assert_eq!(args.end.as_deref(), Some("105"));
                assert_eq!(args.out.as_deref(), Some(Path::new("/tmp/c.wav")));
                assert!(args.json);
            }
            _ => panic!("expected Clip command"),
        }
        assert!(parse_cli(["minutes", "clip", "a.wav"]).is_err());
        assert!(parse_cli(["minutes", "clip", "a.wav", "--start", "1"]).is_err());
        assert!(
            parse_cli(["minutes", "clip", "a.wav", "1-2", "--start", "1", "--end", "2"]).is_err()
        );
    }

    #[test]
    fn doc_watch_cli_parsing_handles_optional_session() {
        let cli = parse_cli(["minutes", "doc", "watch"]).unwrap();
        match cli.command {
            Commands::Doc { action } => match *action {
                doc_cli::DocAction::Watch { session } => assert!(session.is_none()),
                other => panic!("expected DocAction::Watch, got {other:?}"),
            },
            _ => panic!("expected Doc command"),
        }

        let cli = parse_cli(["minutes", "doc", "watch", "--session", "s-99"]).unwrap();
        match cli.command {
            Commands::Doc { action } => match *action {
                doc_cli::DocAction::Watch { session } => {
                    assert_eq!(session.as_deref(), Some("s-99"))
                }
                other => panic!("expected DocAction::Watch, got {other:?}"),
            },
            _ => panic!("expected Doc command"),
        }
    }

    /// Issue #1000: `--sherpa` must not spend 639 MB and rewrite the engine on a
    /// build that cannot run sherpa. This asserts the guard exists and refuses
    /// before either side effect, rather than warning after both.
    ///
    /// The needle is assembled at runtime so this test cannot match itself.
    #[test]
    fn setup_sherpa_refuses_before_downloading_on_a_build_without_the_feature() {
        let source: String = include_str!("main.rs")
            .split_whitespace()
            .collect::<Vec<_>>()
            .join(" ");

        let guard = format!(
            "{}{}",
            "if select_sherpa && !cfg!(feature = ", "\"engine-sherpa\") {"
        );
        let position = source
            .find(&guard)
            .expect("the --sherpa build-capability guard is gone");

        let download = source
            .find("Installing sherpa-onnx parakeet-tdt-0.6b-v3")
            .expect("the download banner moved; update this guard");
        let write = source
            .find(&format!(
                "{}{}",
                "cfg.transcription.engine = ", "\"sherpa\".to_string();"
            ))
            .expect("the engine write moved; update this guard");

        assert!(
            position < download,
            "the guard must refuse before anything is downloaded"
        );
        assert!(
            position < write,
            "the guard must refuse before the engine is written to config"
        );
    }

    /// The same listing that recommended sherpa is what sent the reporter to
    /// `--sherpa` in the first place, so it has to be capability-aware too.
    #[test]
    fn setup_list_does_not_recommend_sherpa_on_a_build_without_it() {
        let source: String = include_str!("main.rs")
            .split_whitespace()
            .collect::<Vec<_>>()
            .join(" ");

        assert!(
            source.contains("Sherpa engine (not available in this build):"),
            "the listing no longer has a branch for builds that cannot run sherpa"
        );
        assert!(
            source.contains(&format!(
                "{}{}",
                "if cfg!(feature = ", "\"engine-sherpa\") { eprintln!(\"Sherpa engine (recommended"
            )) || source.contains("Sherpa engine (recommended for multilingual / SOTA, --sherpa):"),
            "the recommended-sherpa line is missing entirely"
        );
    }
    /// Parse CLI args on a thread with a generous stack. `Commands` has
    /// ~70 variants and clap's derive parser builds large temporaries in
    /// debug builds; on Windows the default test-thread stack overflowed
    /// (`STATUS_STACK_OVERFLOW` in `copilot_start_parses_goal_and_surface`
    /// on #883). Production parsing runs once on the main thread and is
    /// unaffected; this keeps the tests honest without shrinking coverage.
    pub(super) fn parse_cli<I, T>(args: I) -> Result<Cli, clap::Error>
    where
        I: IntoIterator<Item = T>,
        T: Into<std::ffi::OsString> + Clone,
    {
        let args: Vec<std::ffi::OsString> = args.into_iter().map(Into::into).collect();
        std::thread::Builder::new()
            .name("cli-parse-test".into())
            .stack_size(16 * 1024 * 1024)
            .spawn(move || Cli::try_parse_from(args))
            .expect("spawn cli parse thread")
            .join()
            .expect("cli parse thread panicked")
    }

    use super::*;
    use minutes_core::autoresearch::{
        DecodeHintEvalCaseResult, DecodeHintEvalHintDebug, DecodeHintEvalOptions,
        DecodeHintEvalReport, DecodeHintEvalTotals, DecodeHintEvalTranscriptMetrics,
    };
    use serde_json::json;
    use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
    use std::sync::{Arc, Mutex, MutexGuard, OnceLock};

    #[cfg(feature = "parakeet")]
    #[derive(Serialize)]
    struct DummyTranscript {
        transcript: String,
        segments: Vec<String>,
    }

    fn test_guard() -> MutexGuard<'static, ()> {
        static LOCK: OnceLock<Mutex<()>> = OnceLock::new();
        LOCK.get_or_init(|| Mutex::new(()))
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
    }

    fn with_temp_home<T>(f: impl FnOnce(&Path) -> T) -> T {
        let _guard = test_guard();
        with_temp_home_unlocked(f)
    }

    fn with_temp_home_unlocked<T>(f: impl FnOnce(&Path) -> T) -> T {
        let dir = std::env::temp_dir().join(format!(
            "minutes-cli-test-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap_or_default()
                .as_nanos()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        let _restore_home = EnvRestore::capture("HOME");
        let _restore_userprofile = EnvRestore::capture("USERPROFILE");
        let _restore_xdg_config_home = EnvRestore::capture("XDG_CONFIG_HOME");
        let _cleanup = TempDirCleanup(dir.clone());
        std::env::set_var("HOME", &dir);
        std::env::set_var("USERPROFILE", &dir);
        std::env::set_var("XDG_CONFIG_HOME", dir.join(".config"));
        f(&dir)
    }

    struct EnvRestore {
        key: &'static str,
        prior: Option<std::ffi::OsString>,
    }

    impl EnvRestore {
        fn capture(key: &'static str) -> Self {
            Self {
                key,
                prior: std::env::var_os(key),
            }
        }
    }

    impl Drop for EnvRestore {
        fn drop(&mut self) {
            if let Some(value) = self.prior.take() {
                std::env::set_var(self.key, value);
            } else {
                std::env::remove_var(self.key);
            }
        }
    }

    struct TempDirCleanup(PathBuf);

    impl Drop for TempDirCleanup {
        fn drop(&mut self) {
            std::fs::remove_dir_all(&self.0).ok();
        }
    }

    fn set_cli_restricted_policy(value: Option<&str>) -> EnvRestore {
        const KEY: &str = "MINUTES_CLI_RESTRICTED_POLICY";
        let restore = EnvRestore::capture(KEY);
        if let Some(value) = value {
            std::env::set_var(KEY, value);
        } else {
            std::env::remove_var(KEY);
        }
        restore
    }

    fn call_preflight(
        system_audio_ready: bool,
        blocking_reason: Option<&str>,
    ) -> minutes_core::capture::CapturePreflight {
        minutes_core::capture::CapturePreflight {
            intent: RecordingIntent::Call,
            inferred_call_app: None,
            input_device: "MacBook Pro Microphone".into(),
            system_audio_ready,
            allow_degraded: false,
            microphone_permission: Default::default(),
            screen_recording_permission: Default::default(),
            blocking_reason: blocking_reason.map(str::to_string),
            blocking_kind: None,
            warnings: Vec::new(),
        }
    }

    #[test]
    fn live_records_both_sides_only_with_a_ready_route_and_a_live_sidecar() {
        assert!(live_both_sides_decision(true, &call_preflight(true, None)).is_ok());

        let no_route = live_both_sides_decision(true, &call_preflight(false, None)).unwrap_err();
        assert!(no_route.contains("No system-audio route"), "{no_route}");

        let no_sidecar = live_both_sides_decision(false, &call_preflight(true, None)).unwrap_err();
        assert!(no_sidecar.contains("recording_sidecar"), "{no_sidecar}");

        let blocked = live_both_sides_decision(
            true,
            &call_preflight(true, Some("Grant Screen Recording permission.")),
        )
        .unwrap_err();
        assert_eq!(blocked, "Grant Screen Recording permission.");
    }

    #[test]
    fn call_capture_uses_the_tap_instead_of_an_installed_loopback_device() {
        let mut config = Config::default();
        config.recording.capture_backend = "core-audio-tap".into();
        resolve_recording_device_overrides(&mut config, &[], None, true).unwrap();
        let sources = config.recording.sources.expect("call sources set");
        assert_eq!(sources.call.as_deref(), Some("core-audio-tap"));
        assert!(config.recording.device.is_none());
    }

    #[cfg(target_os = "windows")]
    #[test]
    fn windows_call_capture_keeps_the_call_source_from_the_config() {
        let mut config = Config::default();
        config.recording.sources = Some(minutes_core::config::SourcesConfig {
            voice: None,
            call: Some("CABLE Output".into()),
        });
        resolve_recording_device_overrides(&mut config, &[], None, true).unwrap();
        let sources = config.recording.sources.expect("call sources set");
        assert_eq!(sources.call.as_deref(), Some("CABLE Output"));
    }

    #[cfg(target_os = "windows")]
    #[test]
    fn windows_call_capture_does_not_give_pocketstation_a_loopback_route() {
        let mut config = Config::default();
        config.recording.capture_backend = "pocketstation".into();
        resolve_recording_device_overrides(&mut config, &[], None, true).unwrap();
        assert!(config.recording.sources.is_none());
    }

    #[test]
    fn live_mic_only_flag_parses() {
        let cli = parse_cli(["minutes", "live", "--mic-only"]).unwrap();
        assert!(matches!(cli.command, Commands::Live { mic_only: true, .. }));
        let cli = parse_cli(["minutes", "live"]).unwrap();
        assert!(matches!(
            cli.command,
            Commands::Live {
                mic_only: false,
                ..
            }
        ));
    }

    #[test]
    fn temp_home_restores_all_process_state_after_unwind() {
        let _guard = test_guard();
        let _restore_home = EnvRestore::capture("HOME");
        let _restore_userprofile = EnvRestore::capture("USERPROFILE");
        let _restore_xdg = EnvRestore::capture("XDG_CONFIG_HOME");
        std::env::set_var("HOME", "/minutes-test-original-home");
        std::env::set_var("USERPROFILE", "/minutes-test-original-profile");
        std::env::set_var("XDG_CONFIG_HOME", "/minutes-test-original-xdg");
        let temporary = Arc::new(Mutex::new(None::<PathBuf>));
        let captured = temporary.clone();

        let panic = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            with_temp_home_unlocked(|path| {
                *captured.lock().unwrap() = Some(path.to_path_buf());
                panic!("forced temp-home unwind");
            });
        }));

        assert!(panic.is_err());
        assert_eq!(
            std::env::var_os("HOME").as_deref(),
            Some(std::ffi::OsStr::new("/minutes-test-original-home"))
        );
        assert_eq!(
            std::env::var_os("USERPROFILE").as_deref(),
            Some(std::ffi::OsStr::new("/minutes-test-original-profile"))
        );
        assert_eq!(
            std::env::var_os("XDG_CONFIG_HOME").as_deref(),
            Some(std::ffi::OsStr::new("/minutes-test-original-xdg"))
        );
        assert!(!temporary.lock().unwrap().as_ref().unwrap().exists());
    }

    fn direct_policy_meeting(title: &str, sensitivity: &str) -> String {
        format!(
            "---\ntitle: {title}\ntype: meeting\ndate: 2026-07-15T12:00:00Z\nduration: 30m\nstatus: complete\nsensitivity: {sensitivity}\nattendees: [Private Person]\nspeaker_map:\n  - speaker_label: SPEAKER_1\n    name: Private Person\n    confidence: medium\n    source: llm\n---\n\n## Transcript\n\n[SPEAKER_1 0:00] DIRECT_POLICY_CANARY\n"
        )
    }

    #[cfg(feature = "whisper")]
    #[test]
    fn dictation_model_missing_message_includes_exact_repair_command() {
        let event = minutes_core::dictation::DictationEvent::ModelMissing {
            model: "small".into(),
            expected_path: "/tmp/models/ggml-small.bin".into(),
            setup_command: "rm \"/tmp/models/ggml-small.bin\" && minutes setup --model small"
                .into(),
        };

        let message = dictation_model_missing_message(&event).unwrap();
        assert!(message.contains("Dictation model not installed: small"));
        assert!(message.contains("Expected: /tmp/models/ggml-small.bin"));
        assert!(message
            .contains("Fix: rm \"/tmp/models/ggml-small.bin\" && minutes setup --model small"));
    }

    fn attr(
        label: &str,
        name: &str,
        confidence: minutes_core::diarize::Confidence,
    ) -> minutes_core::diarize::SpeakerAttribution {
        minutes_core::diarize::SpeakerAttribution {
            speaker_label: label.into(),
            name: name.into(),
            confidence,
            source: minutes_core::diarize::AttributionSource::Llm,
        }
    }

    #[test]
    fn shell_quote_arg_leaves_slugs_bare_and_quotes_spaces() {
        assert_eq!(shell_quote_arg("jun-rei"), "jun-rei");
        assert_eq!(shell_quote_arg("junrei_v2"), "junrei_v2");
        assert_eq!(shell_quote_arg("Jun Rei"), "\"Jun Rei\"");
        assert_eq!(shell_quote_arg("a\"b"), "\"a\\\"b\"");
    }

    #[test]
    fn parakeet_setup_and_hidden_tools_report_transport_unavailable() {
        let helper_error = ensure_parakeet_cli_selectable()
            .expect_err("Parakeet must not be exposed without secure transport");
        assert!(helper_error
            .to_string()
            .contains("cannot receive secure private audio"));
        assert!(helper_error.to_string().contains("Whisper remains active"));

        let setup_error = cmd_setup_parakeet("tdt-ctc-110m")
            .expect_err("setup must refuse before writing install assets");
        assert!(setup_error
            .to_string()
            .contains("installing model assets does not bypass"));
    }

    #[test]
    fn format_merge_command_uses_first_slug_as_canonical() {
        let slugs = vec![
            "junrei".to_string(),
            "junlei".to_string(),
            "jun-rei".to_string(),
        ];
        assert_eq!(
            format_merge_command(&slugs),
            "minutes people merge junrei junlei jun-rei"
        );
        // A name with a space gets quoted.
        let slugs = vec!["jun rei".to_string(), "junlei".to_string()];
        assert_eq!(
            format_merge_command(&slugs),
            "minutes people merge \"jun rei\" junlei"
        );
    }

    #[test]
    fn resolve_person_token_matches_slug_then_name_else_literal() {
        let people = vec![minutes_core::graph::PersonSummary {
            slug: "jun-rei".into(),
            name: "Jun Rei".into(),
            meeting_count: 3,
            last_seen: String::new(),
            days_since: 0.0,
            open_commitments: 0,
            top_topics: vec![],
            score: 0.0,
            losing_touch: false,
        }];
        // slug match (case-insensitive) -> display name, resolved
        assert_eq!(
            resolve_person_token("JUN-REI", &people),
            ("Jun Rei".into(), true)
        );
        // exact name match -> resolved
        assert_eq!(
            resolve_person_token("jun rei", &people),
            ("Jun Rei".into(), true)
        );
        // no match -> literal, unresolved
        assert_eq!(
            resolve_person_token("Bobby", &people),
            ("Bobby".into(), false)
        );
    }

    #[test]
    fn merge_speaker_map_never_downgrades_high() {
        use minutes_core::diarize::Confidence;
        let existing = vec![attr("SPEAKER_00", "Sarah", Confidence::High)];
        let fresh = vec![
            attr("SPEAKER_00", "Someone Else", Confidence::Medium),
            attr("SPEAKER_01", "Dan", Confidence::Medium),
        ];
        let merged = merge_speaker_map(&existing, &fresh);
        let s0 = merged
            .iter()
            .find(|a| a.speaker_label == "SPEAKER_00")
            .unwrap();
        assert_eq!(s0.name, "Sarah", "existing High must survive");
        assert_eq!(s0.confidence, Confidence::High);
        let s1 = merged
            .iter()
            .find(|a| a.speaker_label == "SPEAKER_01")
            .unwrap();
        assert_eq!(s1.name, "Dan", "fresh fills in unmapped labels");
    }

    #[test]
    fn assistant_restricted_policy_is_fail_closed_only_for_explicit_deny() {
        assert!(!restricted_content_policy_allows_override(Some("deny")));
        assert!(!restricted_content_policy_allows_override(Some(" DENY ")));
        assert!(restricted_content_policy_allows_override(None));
        assert!(restricted_content_policy_allows_override(Some(
            "logged-override"
        )));
    }

    #[test]
    fn merge_speaker_map_preserves_high_on_duplicate_existing_labels() {
        use minutes_core::diarize::Confidence;
        // Malformed frontmatter: same label listed twice, High then Medium.
        let existing = vec![
            attr("SPEAKER_00", "Sarah", Confidence::High),
            attr("SPEAKER_00", "sarah lower", Confidence::Medium),
        ];
        // Even with an empty fresh map, the High entry must not be lost.
        let merged = merge_speaker_map(&existing, &[]);
        let s0 = merged
            .iter()
            .find(|a| a.speaker_label == "SPEAKER_00")
            .unwrap();
        assert_eq!(s0.name, "Sarah");
        assert_eq!(s0.confidence, Confidence::High);
        assert_eq!(merged.len(), 1, "duplicate labels collapse to one");
    }

    // The transcript_section fence/heading tests moved to
    // minutes-core::markdown (section-range parser), which now owns the logic.

    #[test]
    fn recording_consent_explicit_basis_still_reminds_in_remind_mode() {
        let config = Config::default();

        let resolved = prepare_recording_consent(
            &config,
            Some("verbal_all_parties"),
            Some("Read aloud."),
            false,
            || panic!("prompt should not run for explicit basis"),
        )
        .unwrap();

        assert_eq!(resolved.basis, ConsentBasis::VerbalAllParties);
        assert_eq!(resolved.notice.as_deref(), Some("Read aloud."));
        assert_eq!(
            resolved.reminder.as_deref(),
            Some(config.consent.disclosure_script.as_str())
        );
        assert_eq!(resolved.warning, None);
    }

    #[test]
    fn recording_consent_does_not_fabricate_notice_from_disclosure_script() {
        let config = Config::default();

        let resolved = prepare_recording_consent(&config, Some("na"), None, false, || {
            panic!("prompt should not run for explicit basis")
        })
        .unwrap();

        assert_eq!(resolved.basis, ConsentBasis::NotApplicable);
        assert_eq!(resolved.notice, None);
        assert!(resolved.reminder.is_some());
        assert_eq!(resolved.warning, None);
    }

    #[test]
    fn recording_consent_require_non_tty_does_not_prompt() {
        let mut config = Config::default();
        config.consent.mode = ConsentMode::Require;
        let prompt_calls = AtomicUsize::new(0);

        let resolved = prepare_recording_consent(&config, None, None, false, || {
            prompt_calls.fetch_add(1, Ordering::SeqCst);
            Ok(true)
        })
        .unwrap();

        assert_eq!(resolved.basis, ConsentBasis::Unattested);
        assert!(resolved.warning.is_some());
        assert!(resolved.reminder.is_some());
        assert_eq!(prompt_calls.load(Ordering::SeqCst), 0);
    }

    #[test]
    fn recording_consent_rejects_unknown_basis() {
        let err =
            parse_recording_consent_basis("made_up_basis").expect_err("unknown basis should error");

        assert!(err.to_string().contains("unknown consent basis"));
    }

    #[test]
    fn a_failed_start_leaves_the_interrupted_sidecars_for_recover() {
        // #1412 review: a start that hits an interrupted recording must fail
        // before it writes its own start stamp, consent, context or
        // metadata, so `--recover` archives the crashed session's files.
        with_temp_home(|_| {
            let data = minutes_core::config::Config::minutes_dir();
            std::fs::create_dir_all(&data).unwrap();
            std::fs::write(data.join("current.wav"), vec![1u8; 4096]).unwrap();
            let sidecars = [
                ("current-notes.md", "-notes.md", "interrupted notes"),
                ("current-context.txt", "-context.txt", "interrupted context"),
                (
                    "current-consent.json",
                    "-consent.json",
                    "interrupted consent",
                ),
                ("recording-start.txt", "-start.txt", "interrupted start"),
                ("recording-meta.json", "-meta.json", "interrupted meta"),
            ];
            for (name, _, body) in sidecars {
                std::fs::write(data.join(name), body).unwrap();
            }

            let error = claim_recording_slot().unwrap_err().to_string();
            assert!(error.contains("minutes record --recover"), "{error}");
            assert!(
                !minutes_core::pid::pid_path().exists(),
                "a failed start must release the PID"
            );

            let base = minutes_core::pid::archive_interrupted_recording()
                .unwrap()
                .expect("interrupted files to archive");
            let prefix = base.file_name().unwrap().to_str().unwrap().to_owned();
            assert_eq!(
                std::fs::read(data.join(format!("{prefix}.wav"))).unwrap(),
                vec![1u8; 4096]
            );
            for (name, suffix, body) in sidecars {
                assert_eq!(
                    std::fs::read_to_string(data.join(format!("{prefix}{suffix}"))).unwrap(),
                    body,
                    "{name} should be the interrupted session's"
                );
            }

            // With the leftovers archived, the next start claims the slot.
            claim_recording_slot().unwrap();
            minutes_core::pid::remove().unwrap();
        });
    }

    #[test]
    fn recording_consent_sidecar_round_trip_from_cli_resolution() {
        with_temp_home(|_| {
            let config = Config::default();
            let resolved = prepare_recording_consent(
                &config,
                Some("notice_in_invite"),
                Some("Included in the invite."),
                false,
                || panic!("prompt should not run for explicit basis"),
            )
            .unwrap();

            minutes_core::notes::save_consent(Some(resolved.basis), resolved.notice.as_deref())
                .unwrap();
            let (basis, notice) = minutes_core::notes::load_consent();

            assert_eq!(basis, Some(ConsentBasis::NoticeInInvite));
            assert_eq!(notice.as_deref(), Some("Included in the invite."));
        });
    }

    #[test]
    fn sensitive_cli_start_stop_non_tty_marks_debrief_pending() {
        with_temp_home(|home| {
            let config = Config {
                output_dir: home.join("meetings"),
                ..Config::default()
            };
            cmd_sensitive(
                SensitiveAction::Start {
                    title: Some("Board sync".into()),
                },
                &config,
            )
            .unwrap();
            cmd_sensitive(SensitiveAction::Stop, &config).unwrap();

            let meeting = std::fs::read_dir(&config.output_dir)
                .unwrap()
                .filter_map(|entry| entry.ok().map(|entry| entry.path()))
                .find(|path| path.extension().and_then(|ext| ext.to_str()) == Some("md"))
                .expect("sensitive meeting markdown");
            let content = std::fs::read_to_string(meeting).unwrap();
            assert!(content.contains("capture: none"));
            assert!(content.contains("sensitivity: restricted"));
            assert!(content.contains("debrief: pending"));
        });
    }

    fn sample_decode_hint_eval_report_with_allowed_failures() -> DecodeHintEvalReport {
        DecodeHintEvalReport {
            generated_at: "2026-04-23T12:00:00Z".into(),
            corpus_path: PathBuf::from("/tmp/corpus.json"),
            options: DecodeHintEvalOptions::default(),
            totals: DecodeHintEvalTotals {
                cases_total: 2,
                cases_passed: 2,
                cases_failed: 0,
                cases_allowed_failures: 1,
                improved_cases: 1,
                regressed_cases: 0,
                average_delta_wer: -0.01,
            },
            cases: vec![
                DecodeHintEvalCaseResult {
                    id: "self-intro-whisper".into(),
                    engine: "whisper".into(),
                    hint_debug: DecodeHintEvalHintDebug::default(),
                    baseline: DecodeHintEvalTranscriptMetrics {
                        wer: 0.12,
                        focus_hits: vec!["mat".into()],
                        forbidden_hits: vec![],
                        text: String::new(),
                    },
                    candidate: DecodeHintEvalTranscriptMetrics {
                        wer: 0.09,
                        focus_hits: vec!["mat".into(), "leadernet".into()],
                        forbidden_hits: vec![],
                        text: String::new(),
                    },
                    delta_wer: -0.03,
                    max_wer_regression: Some(0.03),
                    required_terms: vec!["mat".into(), "leadernet".into()],
                    forbidden_terms: vec![],
                    passed: true,
                    status: "pass".into(),
                    failure_reasons: vec![],
                    allowed_failure_reasons: vec![],
                },
                DecodeHintEvalCaseResult {
                    id: "external-proper-noun-research".into(),
                    engine: "parakeet".into(),
                    hint_debug: DecodeHintEvalHintDebug::default(),
                    baseline: DecodeHintEvalTranscriptMetrics {
                        wer: 0.10,
                        focus_hits: vec!["pdf toolkit".into()],
                        forbidden_hits: vec![],
                        text: String::new(),
                    },
                    candidate: DecodeHintEvalTranscriptMetrics {
                        wer: 0.10,
                        focus_hits: vec!["pdf toolkit".into()],
                        forbidden_hits: vec![],
                        text: String::new(),
                    },
                    delta_wer: 0.0,
                    max_wer_regression: Some(0.02),
                    required_terms: vec!["casey rowan".into()],
                    forbidden_terms: vec![],
                    passed: true,
                    status: "allowed-failure".into(),
                    failure_reasons: vec![],
                    allowed_failure_reasons: vec![
                        "missing required hinted term 'casey rowan'".into()
                    ],
                },
            ],
            failure_messages: vec![],
        }
    }

    fn sample_decode_hint_eval_report_with_failures() -> DecodeHintEvalReport {
        DecodeHintEvalReport {
            generated_at: "2026-04-23T12:00:00Z".into(),
            corpus_path: PathBuf::from("/tmp/corpus.json"),
            options: DecodeHintEvalOptions::default(),
            totals: DecodeHintEvalTotals {
                cases_total: 1,
                cases_passed: 0,
                cases_failed: 1,
                cases_allowed_failures: 0,
                improved_cases: 0,
                regressed_cases: 1,
                average_delta_wer: 0.03,
            },
            cases: vec![DecodeHintEvalCaseResult {
                id: "case-1".into(),
                engine: "parakeet".into(),
                hint_debug: DecodeHintEvalHintDebug::default(),
                baseline: DecodeHintEvalTranscriptMetrics {
                    wer: 0.12,
                    focus_hits: vec![],
                    forbidden_hits: vec![],
                    text: String::new(),
                },
                candidate: DecodeHintEvalTranscriptMetrics {
                    wer: 0.15,
                    focus_hits: vec![],
                    forbidden_hits: vec!["matt mullenweg".into()],
                    text: String::new(),
                },
                delta_wer: 0.03,
                max_wer_regression: Some(0.02),
                required_terms: vec!["alex chen".into()],
                forbidden_terms: vec!["matt mullenweg".into()],
                passed: false,
                status: "fail".into(),
                failure_reasons: vec!["contains forbidden hinted term 'matt mullenweg'".into()],
                allowed_failure_reasons: vec![],
            }],
            failure_messages: vec!["case-1 contains forbidden hinted term 'matt mullenweg'".into()],
        }
    }

    #[test]
    fn parse_qmd_collection_names_extracts_collection_headers() {
        let output = r#"Collections (2):

minutes (qmd://minutes/)
  Pattern:  **/*.md
  Files:    12
  Updated:  1h ago

life (qmd://life/)
  Pattern:  **/*.md
  Files:    100
  Updated:  2d ago
"#;

        let collections = parse_qmd_collection_names(output).unwrap();
        assert_eq!(collections, vec!["minutes".to_string(), "life".to_string()]);

        assert_eq!(
            parse_qmd_collection_names(
                "No collections found.\nRun 'qmd collection add .' to create one.\n"
            )
            .unwrap(),
            Vec::<String>::new()
        );
        assert!(parse_qmd_collection_names("No collections found.\n").is_err());
        assert_eq!(
            parse_qmd_collection_names(
                "Collections (1):\n\nminutes (qmd://minutes/)\n  Ignore: archive/**\n  [excluded]\n  Files: 3\n"
            )
            .unwrap(),
            vec!["minutes".to_string()]
        );
    }

    #[test]
    fn qmd_capabilities_and_help_do_not_advertise_persistence() {
        let report = build_capability_report();
        assert_eq!(report.features.get("qmd_collection_status"), Some(&false));
        assert_eq!(report.features.get("register_qmd_collection"), Some(&false));

        let help = parse_cli(["minutes", "qmd", "--help"])
            .err()
            .expect("qmd help exits through clap")
            .to_string();
        assert!(help.contains("status or cleanup"));
        assert!(!help.to_lowercase().contains("register"));

        let parsed = parse_cli(["minutes", "qmd", "cleanup"])
            .expect("cleanup must be the advertised persistent-QMD remediation");
        assert!(matches!(
            parsed.command,
            Commands::Qmd { action, .. } if action == "cleanup"
        ));
    }

    #[test]
    fn graph_cli_help_advertises_the_restored_bounded_projection() {
        assert_eq!(
            build_capability_report()
                .features
                .get("relationship_map_policy_fresh_v1"),
            Some(&true)
        );
        assert_eq!(
            build_capability_report()
                .features
                .get("policy_projection_worker_v1"),
            Some(&true)
        );
        for args in [
            ["minutes", "people", "--help"].as_slice(),
            ["minutes", "people", "merge", "--help"].as_slice(),
            ["minutes", "commitments", "--help"].as_slice(),
        ] {
            let help = parse_cli(args)
                .err()
                .expect("graph help exits through clap")
                .to_string()
                .to_lowercase();
            assert!(!help.contains("temporarily unavailable"), "{help}");
            assert!(!help.contains("#513"), "{help}");
        }
    }

    /// A declared length is a limit, not a hint, and its absence is not
    /// permission to write forever. Without this, a response that never ends
    /// writes until the disk is full, because the loop reads to EOF and checks
    /// the length afterwards.
    #[test]
    fn a_download_is_bounded_whether_or_not_a_length_is_declared() {
        // Declared and plausible: that is the limit.
        assert_eq!(download_byte_cap(Some(1_867)), 1_867);
        assert_eq!(
            download_byte_cap(Some(3 * 1024 * 1024 * 1024)),
            3 * 1024 * 1024 * 1024
        );

        // Nothing declared: the ceiling applies rather than no limit at all.
        assert_eq!(download_byte_cap(None), MAX_DOWNLOAD_BYTES);

        // Declared above the ceiling is not trusted either.
        assert_eq!(download_byte_cap(Some(u64::MAX)), MAX_DOWNLOAD_BYTES);
        assert_eq!(
            download_byte_cap(Some(MAX_DOWNLOAD_BYTES + 1)),
            MAX_DOWNLOAD_BYTES
        );

        // A zero-length body is legal and must not become the ceiling.
        assert_eq!(download_byte_cap(Some(0)), 0);
    }

    #[test]
    fn setup_sherpa_model_is_explicit_and_rejects_other_model_selectors() {
        let parsed = parse_cli(["minutes", "setup", "--sherpa-model", "orukeet"]).unwrap();
        assert!(matches!(
            parsed.command,
            Commands::Setup { sherpa_model: Some(model), .. } if model == "orukeet"
        ));
        let parsed = parse_cli(["minutes", "setup"]).unwrap();
        assert!(matches!(
            parsed.command,
            Commands::Setup {
                sherpa_model: None,
                ..
            }
        ));
        for other in [
            "--sherpa",
            "--parakeet",
            "--vad",
            "--list",
            "--diarization",
            "--demo",
        ] {
            assert!(parse_cli(["minutes", "setup", "--sherpa-model", "orukeet", other]).is_err());
        }
        assert!(parse_cli([
            "minutes",
            "setup",
            "--sherpa-model",
            "orukeet",
            "--model",
            "small"
        ])
        .is_err());
        assert!(parse_cli(["minutes", "setup", "--sherpa-model", "unknown"]).is_err());
        assert!(parse_cli(["minutes", "setup", "--sherpa-model"]).is_err());
        assert!(parse_cli(["minutes", "setup", "--orukeet"]).is_err());
    }

    #[test]
    fn setup_orukeet_preserves_config_edits_made_during_download() {
        let temp = tempfile::tempdir().unwrap();
        let path = temp.path().join("config.toml");
        let original = Config::default();
        original.save_to(&path).unwrap();
        let installed = temp.path().join("verified-model");

        cmd_setup_orukeet_with(&original, &path, |_| {
            let mut edited = Config::load_strict_from(&path).unwrap();
            edited.transcription.language = Some("fr".into());
            edited.transcription.model = "large-v3".into();
            edited.save_to(&path).unwrap();
            Ok(installed.clone())
        })
        .unwrap();

        let saved = Config::load_strict_from(&path).unwrap();
        assert_eq!(saved.transcription.language.as_deref(), Some("fr"));
        assert_eq!(saved.transcription.model, "large-v3");
        assert_eq!(saved.transcription.engine, "sherpa");
        assert_eq!(Path::new(&saved.transcription.sherpa_model_dir), installed);
    }

    #[test]
    fn setup_orukeet_does_not_overwrite_config_damaged_during_download() {
        let temp = tempfile::tempdir().unwrap();
        let path = temp.path().join("config.toml");
        let original = Config::default();
        original.save_to(&path).unwrap();
        let damaged = b"[transcription\n";

        let result = cmd_setup_orukeet_with(&original, &path, |_| {
            std::fs::write(&path, damaged).unwrap();
            Ok(temp.path().join("verified-model"))
        });
        assert!(result.is_err());
        assert_eq!(std::fs::read(path).unwrap(), damaged);
    }

    #[test]
    fn setup_sherpa_refuses_managed_custom_directory_without_changing_files() {
        let temp = tempfile::tempdir().unwrap();
        let dir = temp.path().join("my-selected-model");
        std::fs::create_dir(&dir).unwrap();
        let mut config = Config::default();
        config.transcription.engine = "sherpa".into();
        config.transcription.sherpa_model_dir = dir.to_string_lossy().into_owned();
        // A damaged encoder would trigger the legacy download/repair path.
        std::fs::write(dir.join("encoder.int8.onnx"), b"truncated").unwrap();
        std::fs::write(dir.join("tokens.txt"), b"verified tokens").unwrap();

        // The manifest protects a copied install; the lock alone also protects
        // an interrupted installation before the manifest has been published.
        for marker in ["manifest.json", ".install.lock"] {
            std::fs::write(dir.join(marker), b"managed").unwrap();
            let error = cmd_setup_sherpa(&config, true).unwrap_err().to_string();
            assert!(error.contains("setup --sherpa-model orukeet"));
            assert_eq!(std::fs::read(dir.join(marker)).unwrap(), b"managed");
            assert_eq!(
                std::fs::read(dir.join("encoder.int8.onnx")).unwrap(),
                b"truncated"
            );
            assert_eq!(
                std::fs::read(dir.join("tokens.txt")).unwrap(),
                b"verified tokens"
            );
            assert_eq!(std::fs::read_dir(&dir).unwrap().count(), 3);
            std::fs::remove_file(dir.join(marker)).unwrap();
        }
    }

    #[test]
    fn setup_sherpa_keeps_stock_targets_but_reserves_orukeet_directory() {
        let temp = tempfile::tempdir().unwrap();
        let stock = temp.path().join("custom-stock-model");
        ensure_legacy_sherpa_target(&stock).unwrap();
        std::fs::create_dir(&stock).unwrap();
        ensure_legacy_sherpa_target(&stock).unwrap();
        let reserved = temp.path().join(minutes_core::orukeet::MODEL_DIRECTORY);
        assert!(ensure_legacy_sherpa_target(&reserved).is_err());
        assert!(!reserved.exists());
    }

    #[cfg(unix)]
    #[test]
    fn setup_sherpa_refuses_symlink_to_reserved_directory_without_markers() {
        let temp = tempfile::tempdir().unwrap();
        let reserved = temp.path().join(minutes_core::orukeet::MODEL_DIRECTORY);
        std::fs::create_dir(&reserved).unwrap();
        let alias = temp.path().join("selected-alias");
        std::os::unix::fs::symlink(&reserved, &alias).unwrap();
        let mut config = Config::default();
        config.transcription.sherpa_model_dir = alias.to_string_lossy().into_owned();
        assert!(cmd_setup_sherpa(&config, true).is_err());
        assert_eq!(std::fs::read_dir(reserved).unwrap().count(), 0);
    }

    /// Enrollment must persist the name where `Config` will read it back.
    ///
    /// The old code resolved the file itself and only wrote when it already
    /// existed, so on a fresh machine the user typed their name, saw nothing,
    /// and was asked again on the next run.
    #[test]
    fn enrollment_creates_the_config_when_none_exists_yet() {
        let temp = tempfile::tempdir().unwrap();
        let path = temp.path().join("nested").join("config.toml");
        assert!(!path.exists(), "precondition: no config file yet");

        persist_identity_name("Mat", &path).unwrap();

        assert!(path.exists(), "the name must be persisted, not dropped");
        assert_eq!(
            Config::load_from(&path).identity.name.as_deref(),
            Some("Mat")
        );
    }

    /// And it must not discard the rest of the file, including sections this
    /// build does not know about.
    #[test]
    fn enrollment_preserves_the_existing_config() {
        let temp = tempfile::tempdir().unwrap();
        let path = temp.path().join("config.toml");
        let mut existing = Config::default();
        existing.transcription.model = "large-v3".into();
        existing.save_to(&path).unwrap();
        let raw = std::fs::read_to_string(&path).unwrap();
        std::fs::write(
            &path,
            format!("{raw}\n[some_future_section]\nkept = true\n"),
        )
        .unwrap();

        persist_identity_name("Mat", &path).unwrap();

        let saved = Config::load_from(&path);
        assert_eq!(saved.identity.name.as_deref(), Some("Mat"));
        assert_eq!(
            saved.transcription.model, "large-v3",
            "unrelated settings survive"
        );
        assert!(
            std::fs::read_to_string(&path)
                .unwrap()
                .contains("some_future_section"),
            "a section this build does not know must survive the write"
        );
    }

    #[test]
    fn setup_vad_flag_parses_with_default_and_explicit_models() {
        let parsed = parse_cli(["minutes", "setup", "--vad"]).expect("setup --vad must parse");
        assert!(matches!(
            parsed.command,
            Commands::Setup {
                vad: true,
                ref model,
                ..
            } if model.is_none()
        ));

        let parsed = parse_cli(["minutes", "setup", "--vad", "--model", "large-v3"])
            .expect("setup --vad --model large-v3 must parse");
        assert!(matches!(
            parsed.command,
            Commands::Setup {
                vad: true,
                ref model,
                ..
            } if model.as_deref() == Some("large-v3")
        ));
    }

    #[test]
    fn consistency_wiki_flags_parse_cleanly() {
        let parsed = parse_cli([
            "minutes",
            "consistency",
            "--wiki",
            "/tmp/my-wiki",
            "--fail-on-error",
        ])
        .expect("consistency --wiki --fail-on-error must parse");
        assert!(matches!(
            parsed.command,
            Commands::Consistency {
                wiki: Some(ref path),
                fail_on_error: true,
                ..
            } if path == Path::new("/tmp/my-wiki")
        ));
    }

    #[test]
    fn setup_plan_keeps_explicit_model_and_platform_defaults() {
        let explicit = setup_plan_for(Some("medium"), "small", true, false);
        assert_eq!(explicit.whisper_model, "medium");
        assert!(!explicit.install_sherpa);

        let apple_silicon = setup_plan_for(None, "small", true, true);
        assert_eq!(apple_silicon.whisper_model, "small");
        assert!(apple_silicon.install_sherpa);
        assert!(apple_silicon.reason.contains("Apple Silicon"));

        let plugin_missing = setup_plan_for(None, "medium", true, false);
        assert_eq!(plugin_missing.whisper_model, "medium");
        assert!(!plugin_missing.install_sherpa);
        assert!(plugin_missing
            .reason
            .contains("minutes-macos-arm64-sherpa-shared.tar.gz"));
        assert!(plugin_missing.reason.contains("desktop app"));

        let fallback = setup_plan_for(None, "large-v3", false, false);
        assert_eq!(fallback.whisper_model, "large-v3");
        assert!(!fallback.install_sherpa);

        // Tiny remains valid when a user deliberately selected it. Setup must
        // not silently upgrade that choice either.
        let retained = setup_plan_for(None, "tiny", true, true);
        assert_eq!(retained.whisper_model, "tiny");
    }

    #[test]
    fn download_only_requires_one_whisper_model_and_rejects_other_setup_modes() {
        let parsed = parse_cli(["minutes", "setup", "--model", "base", "--download-only"])
            .expect("install-only Whisper setup must parse");
        assert!(matches!(
            parsed.command,
            Commands::Setup {
                download_only: true,
                ..
            }
        ));
        assert!(parse_cli(["minutes", "setup", "--download-only"]).is_err());
        for mode in [
            "--vad",
            "--list",
            "--diarization",
            "--enhance",
            "--parakeet",
            "--sherpa",
            "--demo",
        ] {
            assert!(parse_cli([
                "minutes",
                "setup",
                "--model",
                "base",
                "--download-only",
                mode
            ])
            .is_err());
        }
    }

    #[test]
    fn setup_enhance_flag_parses_default_and_named_models() {
        let parsed = parse_cli(["minutes", "setup", "--enhance"]).expect("setup --enhance parses");
        assert!(matches!(
            parsed.command,
            Commands::Setup {
                enhance: true,
                ref model,
                ..
            } if model.is_none()
        ));

        for model_name in ["deepfilternet3", "mossformer2-tse", "all"] {
            let parsed = parse_cli(["minutes", "setup", "--enhance", "--model", model_name])
                .expect("setup --enhance --model parses");
            assert!(matches!(
                parsed.command,
                Commands::Setup {
                    enhance: true,
                    ref model,
                    ..
                } if model.as_deref() == Some(model_name)
            ));
        }
    }

    #[test]
    fn model_setup_lock_excludes_a_second_process_handle() {
        use fs2::FileExt;

        let temp = tempfile::tempdir().unwrap();
        let first = acquire_model_setup_lock(temp.path()).unwrap();
        let lock_path = temp.path().join(".minutes-model-setup.lock");
        let second = std::fs::OpenOptions::new()
            .read(true)
            .write(true)
            .open(lock_path)
            .unwrap();

        assert!(second.try_lock_exclusive().is_err());
        drop(first);
        second
            .try_lock_exclusive()
            .expect("the next setup process can continue after the first finishes");
    }

    #[test]
    fn setup_vad_uses_custom_model_path_without_changing_config_or_whisper_model() {
        with_temp_home(|home| {
            let model_dir = home.join("custom-models");
            std::fs::create_dir_all(&model_dir).unwrap();
            std::fs::write(
                model_dir.join("ggml-silero-v6.2.0.bin"),
                b"existing ggml VAD model",
            )
            .unwrap();

            #[cfg(feature = "vad-ort")]
            std::fs::write(
                model_dir.join("silero-vad-v6.2.0.onnx"),
                b"existing ONNX VAD model",
            )
            .unwrap();

            let config = Config {
                transcription: minutes_core::config::TranscriptionConfig {
                    model: "large-v3".into(),
                    model_path: model_dir.clone(),
                    ..Config::default().transcription
                },
                ..Config::default()
            };
            config.save().unwrap();
            let config_path = Config::config_path();
            let config_before = std::fs::read(&config_path).unwrap();

            cmd_setup_vad().unwrap();

            assert_eq!(std::fs::read(&config_path).unwrap(), config_before);
            assert!(model_dir.join("ggml-silero-v6.2.0.bin").exists());
            assert!(!model_dir.join("ggml-large-v3.bin").exists());
        });
    }

    #[test]
    fn setup_download_vad_models_skips_existing_files_without_network() {
        let temp = tempfile::tempdir().unwrap();
        let ggml_path = temp.path().join("ggml-silero-v6.2.0.bin");
        std::fs::write(&ggml_path, b"existing ggml VAD model").unwrap();

        #[cfg(feature = "vad-ort")]
        let onnx_path = {
            let path = temp.path().join("silero-vad-v6.2.0.onnx");
            std::fs::write(&path, b"existing ONNX VAD model").unwrap();
            path
        };

        download_vad_models(temp.path()).unwrap();

        assert_eq!(
            std::fs::read(&ggml_path).unwrap(),
            b"existing ggml VAD model"
        );
        #[cfg(feature = "vad-ort")]
        assert_eq!(
            std::fs::read(&onnx_path).unwrap(),
            b"existing ONNX VAD model"
        );
    }

    #[test]
    #[cfg(unix)]
    fn qmd_status_is_explicitly_disabled_and_legacy_register_only_cleans_up() {
        with_temp_home(|dir| {
            let empty_bin = dir.join("empty-bin");
            std::fs::create_dir_all(&empty_bin).unwrap();
            let original_path = std::env::var_os("PATH");
            std::env::set_var("PATH", &empty_bin);

            let config = Config::default();
            let report = qmd_cleanup_status_report("minutes", &config).unwrap();
            assert_eq!(report.schema_version, 2);
            assert!(!report.persistence_enabled);
            assert!(report.cleanup_only);
            assert!(!report.qmd_available);
            assert!(!report.registered);
            // With no qmd on PATH and no marker, mirror, or configured
            // collection in this temp home, there is no registration to
            // revoke. Cleanup used to fail here, which is what left #788
            // reporters with a remediation that could not succeed.
            assert!(report.cleanup_confirmed);
            cmd_qmd("cleanup", "minutes").unwrap();

            // Registering is still refused, unconditionally and for its own
            // reason, and neither message may echo local configuration.
            let error = cmd_qmd("register", "minutes").unwrap_err().to_string();
            assert!(error.contains("Persistent QMD collections are disabled"));
            assert!(!error.contains("engine ="));
            assert!(!error.contains("qmd_collection"));

            if let Some(path) = original_path {
                std::env::set_var("PATH", path);
            } else {
                std::env::remove_var("PATH");
            }
        });
    }

    #[test]
    #[cfg(unix)]
    fn qmd_cleanup_is_not_confirmed_while_an_ownership_marker_survives() {
        // Counterpart to the no-qmd case above. With no qmd on PATH but an
        // ownership marker still on disk, agent readiness blocks, so cleanup
        // must not tell the user it succeeded. Reporting confirmed here sends
        // someone away believing they are unblocked when they are not.
        with_temp_home(|dir| {
            let empty_bin = dir.join("empty-bin");
            std::fs::create_dir_all(&empty_bin).unwrap();
            let original_path = std::env::var_os("PATH");
            std::env::set_var("PATH", &empty_bin);

            let config = Config::default();
            config.ensure_dirs().unwrap();
            std::fs::write(
                minutes_core::knowledge::qmd_owned_target_path_for_tests(),
                br#"{"schema":1,"target":"minutes"}"#,
            )
            .unwrap();

            let report = qmd_cleanup_status_report("minutes", &config).unwrap();
            assert!(!report.qmd_available);
            assert!(
                !report.cleanup_confirmed,
                "a surviving ownership marker must not report a confirmed cleanup"
            );
            assert!(cmd_qmd("cleanup", "minutes").is_err());

            if let Some(path) = original_path {
                std::env::set_var("PATH", path);
            } else {
                std::env::remove_var("PATH");
            }
        });
    }

    #[test]
    #[cfg(unix)]
    fn qmd_cli_removal_confirmation_rejects_malformed_or_indented_presence() {
        use std::os::unix::fs::PermissionsExt;
        with_temp_home(|dir| {
            let bin = dir.join("bin");
            std::fs::create_dir_all(&bin).unwrap();
            let qmd = bin.join("qmd");
            let original_path = std::env::var_os("PATH");
            std::env::set_var("PATH", &bin);
            for (target, list_line) in [
                ("minutes", "minutes"),
                ("minutes", " minutes (qmd://minutes/)"),
                ("Files: private", "Files: private (qmd://files-private/)"),
            ] {
                std::fs::write(
                    &qmd,
                    format!(
                        "#!/bin/sh\nif [ \"$1 $2\" = \"collection list\" ]; then printf '%s\\n' '{}'; exit 0; fi\nexit 1\n",
                        list_line
                    ),
                )
                .unwrap();
                std::fs::set_permissions(&qmd, std::fs::Permissions::from_mode(0o755)).unwrap();
                assert!(remove_qmd_collection_confirmed(target).is_err());
            }
            if let Some(path) = original_path {
                std::env::set_var("PATH", path);
            }
        });
    }

    #[test]
    #[cfg(unix)]
    fn qmd_strict_config_and_helper_errors_are_privacy_safe() {
        use std::os::unix::fs::PermissionsExt;
        with_temp_home(|dir| {
            let bin = dir.join("bin");
            std::fs::create_dir_all(&bin).unwrap();
            let qmd = bin.join("qmd");
            let marker = dir.join("qmd-was-invoked");
            std::fs::write(
                &qmd,
                format!(
                    "#!/bin/sh\n: > '{}'\necho 'PRIVATE-PATH-CANARY' >&2\nexit 1\n",
                    marker.display()
                ),
            )
            .unwrap();
            std::fs::set_permissions(&qmd, std::fs::Permissions::from_mode(0o755)).unwrap();
            let original_path = std::env::var_os("PATH");
            std::env::set_var("PATH", &bin);

            let config_dir = dir.join(".config/minutes");
            std::fs::create_dir_all(&config_dir).unwrap();
            std::fs::write(
                config_dir.join("config.toml"),
                "[search\nPRIVATE-CONFIG-CANARY",
            )
            .unwrap();
            let strict = cmd_qmd("status", "minutes").unwrap_err().to_string();
            assert!(strict.contains("malformed"));
            assert!(!strict.contains("PRIVATE-CONFIG-CANARY"));
            assert!(!marker.exists());

            std::fs::remove_file(config_dir.join("config.toml")).unwrap();
            let report = qmd_status_report("minutes", &Config::default(), false)
                .unwrap_err()
                .to_string();
            assert!(report.contains("could not be safely listed"));
            assert!(!report.contains("PRIVATE-PATH-CANARY"));
            if let Some(path) = original_path {
                std::env::set_var("PATH", path);
            }
        });
    }

    #[test]
    #[cfg(unix)]
    fn qmd_preconfiguration_status_is_read_only_and_reports_physical_attestation() {
        use std::os::unix::fs::PermissionsExt;
        with_temp_home(|dir| {
            let mirror = minutes_core::knowledge::qmd_policy_mirror_path();
            std::fs::create_dir_all(&mirror).unwrap();
            let bin = dir.join("bin");
            std::fs::create_dir_all(&bin).unwrap();
            let remove_marker = dir.join("remove-called");
            let qmd = bin.join("qmd");
            std::fs::write(
                &qmd,
                format!(
                    "#!/bin/sh\ncase \"$1 $2\" in\n  'collection list') printf 'Collections (1):\\n\\nminutes (qmd://minutes/)\\n' ;;\n  'collection show') printf 'Name: minutes\\nPath: {}\\n' ;;\n  'collection remove') : > '{}' ; exit 1 ;;\nesac\n",
                    mirror.display(),
                    remove_marker.display()
                ),
            )
            .unwrap();
            std::fs::set_permissions(&qmd, std::fs::Permissions::from_mode(0o755)).unwrap();
            let original_path = std::env::var_os("PATH");
            std::env::set_var("PATH", &bin);
            let report = qmd_status_report("minutes", &Config::default(), false).unwrap();
            assert!(report.physically_registered);
            assert!(report.attested);
            assert!(report.registered);
            assert!(!remove_marker.exists());
            if let Some(path) = original_path {
                std::env::set_var("PATH", path);
            }
        });
    }

    #[test]
    fn health_json_envelope_includes_effective_transcription_metadata() {
        let value = health_json_envelope(&Config::default(), &[]).unwrap();
        assert_eq!(value["ok"], true);
        assert_eq!(value["command"], "minutes health");
        assert_eq!(value["meta"]["schemaVersion"], 1);
        assert!(value["engine"].is_string());
        assert!(value["effective_engine"].is_string());
        assert!(value["reason"].is_string());
        assert!(value["data"]["engine"].is_string());
        assert!(value["data"]["effective_engine"].is_string());
        assert!(value["data"]["reason"].is_string());
        assert!(value["data"]["model"].is_string());
        assert!(value["meta"]["generatedAt"].is_string());
    }

    #[test]
    fn knowledge_status_bridge_is_hidden_strict_and_privacy_safe() {
        let parsed = parse_cli(["minutes", "knowledge-status", "--json"])
            .expect("trusted MCP bridge must remain callable");
        assert!(matches!(
            parsed.command,
            Commands::KnowledgeStatus { json: true }
        ));
        let readiness = parse_cli(["minutes", "agent-readiness", "--json"])
            .expect("trusted agent-readiness bridge must remain callable");
        assert!(matches!(
            readiness.command,
            Commands::AgentReadiness { json: true }
        ));
        assert!(command_requires_strict_config_bridge(&readiness.command));
        let root = parse_cli(["minutes", "meetings-root", "--json"])
            .expect("trusted meeting-root bridge must remain callable");
        assert!(matches!(
            root.command,
            Commands::MeetingsRoot { json: true }
        ));

        with_temp_home(|dir| {
            let config_dir = dir.join(".config/minutes");
            std::fs::create_dir_all(&config_dir).unwrap();
            std::fs::write(
                config_dir.join("config.toml"),
                "[knowledge\nenabled = true\nPRIVATE-PERSON-CANARY",
            )
            .unwrap();
            let error = cmd_knowledge_status(true).unwrap_err();
            let rendered = error.to_string();
            assert!(rendered.contains("malformed"));
            assert!(!rendered.contains("PRIVATE-PERSON-CANARY"));
        });
    }

    #[test]
    fn ingest_cleanup_failure_is_honest_and_privacy_safe() {
        let error = std::io::Error::other(
            "permission failure at /PRIVATE/PATH/CANARY containing SECRET-CONTENT-CANARY",
        );
        let rendered = knowledge_ingest_failure_message("src-deadbeef", &error);
        assert!(rendered.contains("cleanup/revalidation was not confirmed"));
        assert!(!rendered.contains("derivatives retracted"));
        assert!(!rendered.contains("PRIVATE"));
        assert!(!rendered.contains("SECRET-CONTENT-CANARY"));
    }

    #[test]
    #[cfg(feature = "parakeet")]
    fn parakeet_helper_envelope_flattens_transcript_fields() {
        let envelope = parakeet_helper_envelope(
            "minutes parakeet-helper",
            DummyTranscript {
                transcript: "[0:00] hello".into(),
                segments: vec!["hello".into()],
            },
        );
        let value = serde_json::to_value(envelope).unwrap();
        assert_eq!(value["ok"], true);
        assert_eq!(value["command"], "minutes parakeet-helper");
        assert_eq!(value["transcript"], "[0:00] hello");
        assert_eq!(value["segments"][0], "hello");
        assert_eq!(value["meta"]["schemaVersion"], 1);
    }

    /// Regression guard for issue #163: the helper subcommand must accept
    /// `--fp16` when forwarded by `transcribe::transcribe_with_parakeet`,
    /// AND must continue to parse without it for manual invocations and for
    /// the `use_fp16=false` programmatic path. Pre-fix, clap rejected the
    /// flag on every utterance and silently fell back to spawning parakeet
    /// directly, ending in a confusing error on Ctrl+C and a session-level
    /// fallback to whisper.
    #[test]
    fn resummarize_clap_parses_all_flags() {
        for args in [
            vec!["minutes", "resummarize", "weekly sync"],
            vec!["minutes", "resummarize", "/tmp/m.md", "--apply"],
            vec![
                "minutes",
                "resummarize",
                "m.md",
                "--wait-for-reset",
                "--apply",
            ],
            vec![
                "minutes",
                "resummarize",
                "m.md",
                "--apply",
                "--engine",
                "apple",
                "--template",
                "standup",
                "--ingest",
                "--json",
            ],
        ] {
            let parsed = parse_cli(args).expect("resummarize must parse");
            assert!(matches!(parsed.command, Commands::Resummarize { .. }));
        }
    }

    #[test]
    fn resummarize_ingest_flag_defaults_off_and_parses_on() {
        // The knowledge log is append-only, so ingestion must never be
        // implied by --apply.
        let default = parse_cli(["minutes", "resummarize", "m.md", "--apply"]).unwrap();
        match default.command {
            Commands::Resummarize { ingest, .. } => assert!(!ingest),
            _ => panic!("expected a Resummarize command"),
        }
        let opted = parse_cli(["minutes", "resummarize", "m.md", "--apply", "--ingest"]).unwrap();
        match opted.command {
            Commands::Resummarize { ingest, .. } => assert!(ingest),
            _ => panic!("expected a Resummarize command"),
        }
    }

    #[test]
    fn parakeet_helper_clap_accepts_fp16_flag_present_or_absent() {
        let common = [
            "minutes",
            "parakeet-helper",
            "--binary",
            "/usr/local/bin/parakeet",
            "--model-path",
            "/tmp/model.bin",
            "--audio-path",
            "/tmp/audio.wav",
            "--vocab-path",
            "/tmp/vocab.txt",
            "--model-id",
            "tdt-600m",
        ];

        // Without --fp16: must parse, fp16 must be false.
        let parsed_without = parse_cli(common).expect("parakeet-helper without --fp16 must parse");
        match parsed_without.command {
            Commands::ParakeetHelper { fp16, .. } => assert!(!fp16),
            _ => panic!("expected ParakeetHelper variant"),
        }

        // With --fp16: must parse, fp16 must be true.
        let mut with_fp16: Vec<&str> = common.to_vec();
        with_fp16.push("--fp16");
        let parsed_with = parse_cli(with_fp16).expect("parakeet-helper --fp16 must parse");
        match parsed_with.command {
            Commands::ParakeetHelper { fp16, .. } => assert!(fp16),
            _ => panic!("expected ParakeetHelper variant"),
        }
    }

    #[test]
    fn import_accepts_audio_path_for_recovery_alias() {
        let parsed = parse_cli([
            "minutes",
            "import",
            "/Users/test/.minutes/native-captures/2026-05-19-120148-call.voice.wav",
        ])
        .expect("import must accept audio paths so it can route to process");

        match parsed.command {
            Commands::Import { from, dir, dry_run } => {
                assert_eq!(
                    from,
                    "/Users/test/.minutes/native-captures/2026-05-19-120148-call.voice.wav"
                );
                assert!(dir.is_none());
                assert!(!dry_run);
            }
            _ => panic!("expected Import variant"),
        }
    }

    fn text_import_config(output_dir: PathBuf) -> Config {
        Config {
            output_dir,
            ..Config::default()
        }
    }

    fn imported_markdown_files(output_dir: &Path) -> Vec<PathBuf> {
        let mut paths = std::fs::read_dir(output_dir)
            .unwrap()
            .filter_map(|entry| entry.ok().map(|entry| entry.path()))
            .filter(|path| path.extension().and_then(|extension| extension.to_str()) == Some("md"))
            .collect::<Vec<_>>();
        paths.sort();
        paths
    }

    #[test]
    fn text_import_date_inference_obeys_precedence_and_filename_forms() {
        let modified = Local
            .with_ymd_and_hms(2022, 2, 3, 4, 5, 6)
            .single()
            .unwrap();

        assert_eq!(
            infer_text_import_date(
                "\ndate: 2026-07-01T09:30:45\n",
                "Date: 2026-07-02\n",
                "notes-2026-07-03",
                modified,
            ),
            "2026-07-01T09:30:45"
        );
        assert_eq!(
            infer_text_import_date(
                "",
                "Date: 2026-07-02 @ 10:31\n",
                "notes-2026-07-03",
                modified,
            ),
            "2026-07-02T10:31:00"
        );
        assert_eq!(
            infer_text_import_date("", "", "notes-2026-07-03-1430", modified),
            "2026-07-03T14:30:00"
        );
        assert_eq!(
            infer_text_import_date("", "", "20260704_15-45_notes", modified),
            "2026-07-04T15:45:00"
        );
        assert_eq!(
            infer_text_import_date("", "", "notes-2026-13-40", modified),
            "2022-02-03T04:05:06"
        );
        assert_eq!(
            infer_text_import_date("", "", "notes-20261340", modified),
            "2022-02-03T04:05:06"
        );
    }

    #[test]
    fn text_import_title_inference_obeys_precedence_and_date_fallback() {
        assert_eq!(
            infer_text_import_title(
                "\ntitle: Frontmatter title\n",
                "# Meeting: Heading title\n",
                "filename-title",
                "2026-07-01T00:00:00",
            ),
            "Frontmatter title"
        );
        assert_eq!(
            infer_text_import_title(
                "",
                "# Meeting: Heading title\n",
                "filename-title",
                "2026-07-01T00:00:00",
            ),
            "Heading title"
        );
        assert_eq!(
            infer_text_import_title("", "Body", "filename-title", "2026-07-01T00:00:00"),
            "filename title"
        );
        assert_eq!(
            infer_text_import_title("", "Body", "2026-07-01", "2026-07-01T00:00:00"),
            "Imported note 2026-07-01"
        );
    }

    #[test]
    fn text_import_plain_txt_wraps_body_and_uses_private_permissions() {
        let temp = tempfile::tempdir().unwrap();
        let source_dir = temp.path().join("archive");
        let output_dir = temp.path().join("meetings");
        std::fs::create_dir_all(&source_dir).unwrap();
        std::fs::write(
            source_dir.join("project-notes.txt"),
            "Alice: We should ship it.\nBob: Agreed.\n",
        )
        .unwrap();
        let config = text_import_config(output_dir.clone());

        let summary = import_text_files(&source_dir, false, false, &config).unwrap();
        assert_eq!(
            summary,
            TextImportSummary {
                imported: 1,
                skipped: 0
            }
        );

        let paths = imported_markdown_files(&output_dir);
        assert_eq!(paths.len(), 1);
        let content = std::fs::read_to_string(&paths[0]).unwrap();
        assert!(content.contains("title: \"project notes\""));
        assert!(content.contains("source: text-import"));
        assert!(content.contains("## Transcript\n\nAlice: We should ship it."));
        assert!(content.ends_with("Bob: Agreed.\n"));

        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            assert_eq!(
                std::fs::metadata(&paths[0]).unwrap().permissions().mode() & 0o777,
                0o600
            );
        }
    }

    #[test]
    fn text_import_strips_foreign_frontmatter_and_lifts_fields() {
        let temp = tempfile::tempdir().unwrap();
        let source_dir = temp.path().join("archive");
        let output_dir = temp.path().join("meetings");
        std::fs::create_dir_all(&source_dir).unwrap();
        std::fs::write(
            source_dir.join("obsidian.md"),
            "---\ntitle: Obsidian planning\ndate: 2026-06-15\ntags: [work]\n---\n# Source heading\n\nKeep this body.\n",
        )
        .unwrap();
        let config = text_import_config(output_dir.clone());

        let summary = import_text_files(&source_dir, false, false, &config).unwrap();
        assert_eq!(summary.imported, 1);
        let content = std::fs::read_to_string(&imported_markdown_files(&output_dir)[0]).unwrap();
        assert!(content.contains("title: \"Obsidian planning\""));
        assert!(content.contains("date: 2026-06-15T00:00:00"));
        assert!(!content.contains("tags: [work]"));
        assert!(content.contains("## Transcript\n\n# Source heading\n\nKeep this body.\n"));
    }

    #[test]
    fn text_import_skips_existing_minutes_meeting() {
        let temp = tempfile::tempdir().unwrap();
        let source_dir = temp.path().join("archive");
        let output_dir = temp.path().join("meetings");
        std::fs::create_dir_all(&source_dir).unwrap();
        std::fs::write(
            source_dir.join("minutes.md"),
            "---\ntitle: Existing\ntype: meeting\ndate: 2026-07-01T00:00:00\n---\nBody\n",
        )
        .unwrap();
        let config = text_import_config(output_dir.clone());

        let summary = import_text_files(&source_dir, false, false, &config).unwrap();
        assert_eq!(
            summary,
            TextImportSummary {
                imported: 0,
                skipped: 1
            }
        );
        assert!(imported_markdown_files(&output_dir).is_empty());
    }

    #[test]
    fn text_import_rerun_is_a_no_op() {
        let temp = tempfile::tempdir().unwrap();
        let source_dir = temp.path().join("archive");
        let output_dir = temp.path().join("meetings");
        std::fs::create_dir_all(&source_dir).unwrap();
        std::fs::write(
            source_dir.join("2026-07-01-notes.txt"),
            "A durable transcript.\n",
        )
        .unwrap();
        let config = text_import_config(output_dir);

        let first = import_text_files(&source_dir, false, false, &config).unwrap();
        let second = import_text_files(&source_dir, false, false, &config).unwrap();
        assert_eq!(first.imported, 1);
        assert_eq!(second.imported, 0);
        assert_eq!(second.skipped, 1);
    }

    #[test]
    fn text_import_disambiguates_same_named_files_by_parent() {
        let temp = tempfile::tempdir().unwrap();
        let source_dir = temp.path().join("archive");
        let output_dir = temp.path().join("meetings");
        std::fs::create_dir_all(source_dir.join("alpha")).unwrap();
        std::fs::create_dir_all(source_dir.join("beta")).unwrap();
        for parent in ["alpha", "beta"] {
            std::fs::write(
                source_dir.join(parent).join("notes.txt"),
                "Date: 2026-07-01\nSame inferred title.\n",
            )
            .unwrap();
        }
        let config = text_import_config(output_dir.clone());

        let first = import_text_files(&source_dir, false, false, &config).unwrap();
        assert_eq!(first.imported, 2);
        let names = imported_markdown_files(&output_dir)
            .into_iter()
            .map(|path| path.file_name().unwrap().to_string_lossy().to_string())
            .collect::<Vec<_>>();
        assert_eq!(
            names,
            vec![
                "2026-07-01-notes-beta.md".to_string(),
                "2026-07-01-notes.md".to_string()
            ]
        );

        let second = import_text_files(&source_dir, false, false, &config).unwrap();
        assert_eq!(second.imported, 0);
        assert_eq!(second.skipped, 2);
    }

    #[test]
    fn text_import_requires_dir_for_named_source() {
        let temp = tempfile::tempdir().unwrap();
        let config = text_import_config(temp.path().join("meetings"));
        let error = cmd_import("text", None, false, false, &config).unwrap_err();
        assert!(error.to_string().contains("--dir"));
    }

    #[test]
    fn import_existing_directory_routes_to_text_import() {
        let temp = tempfile::tempdir().unwrap();
        let source_dir = temp.path().join("archive");
        std::fs::create_dir_all(&source_dir).unwrap();
        std::fs::write(source_dir.join("notes.txt"), "Existing transcript\n").unwrap();
        let config = text_import_config(temp.path().join("meetings"));

        cmd_import(source_dir.to_str().unwrap(), None, true, false, &config).unwrap();
    }

    #[test]
    fn text_import_quoted_title_is_valid_yaml_and_extractable() {
        let rendered = render_text_import(
            "Roadmap: the \"Q3\" plan",
            "2026-07-01T00:00:00",
            &[],
            Path::new("notes.txt"),
            "Body\n",
        )
        .unwrap();
        let (frontmatter, _) = minutes_core::markdown::split_frontmatter(&rendered);
        assert!(minutes_core::markdown::extract_field(frontmatter, "title").is_some());
        let yaml: serde_yaml::Value = serde_yaml::from_str(frontmatter).unwrap();
        assert_eq!(yaml["title"], "Roadmap: the \"Q3\" plan");
    }

    #[test]
    fn text_import_skips_non_utf8_file_without_aborting_batch() {
        let temp = tempfile::tempdir().unwrap();
        let source_dir = temp.path().join("archive");
        let output_dir = temp.path().join("meetings");
        std::fs::create_dir_all(&source_dir).unwrap();
        std::fs::write(
            source_dir.join("latin1.txt"),
            [0x4d, 0x65, 0xe9, 0x74, 0x0a],
        )
        .unwrap();
        std::fs::write(source_dir.join("valid.txt"), "A readable transcript.\n").unwrap();
        let config = text_import_config(output_dir.clone());

        let summary = import_text_files(&source_dir, false, false, &config).unwrap();
        assert_eq!(
            summary,
            TextImportSummary {
                imported: 1,
                skipped: 1
            }
        );
        assert_eq!(imported_markdown_files(&output_dir).len(), 1);
    }

    #[test]
    fn looks_like_audio_path_matches_supported_process_formats() {
        assert!(looks_like_audio_path("call.voice.wav"));
        assert!(looks_like_audio_path("meeting.MOV"));
        assert!(looks_like_audio_path("/tmp/memo.m4a"));
        assert!(!looks_like_audio_path("granola"));
        assert!(!looks_like_audio_path("notes.md"));
    }

    #[test]
    fn render_decode_hints_plaintext_summary_surfaces_allowed_failures() {
        let output = render_decode_hints_plaintext_summary(
            &sample_decode_hint_eval_report_with_allowed_failures(),
            Path::new("/tmp/decode-hints/2026-04-23T12-00-00Z"),
            false,
        );

        assert!(output.contains("Decode hint eval: PASS WITH ALLOWED FAILURES"));
        assert!(output.contains("Allowed failures: 1"));
        assert!(output.contains("Allowed-failure cases:"));
        assert!(output.contains("external-proper-noun-research"));
        assert!(output.contains("missing required hinted term 'casey rowan'"));
    }

    #[test]
    fn render_decode_hints_plaintext_summary_surfaces_blocking_failures() {
        let output = render_decode_hints_plaintext_summary(
            &sample_decode_hint_eval_report_with_failures(),
            Path::new("/tmp/decode-hints/2026-04-23T12-00-00Z"),
            true,
        );

        assert!(output.contains("Decode hint eval: FAIL"));
        assert!(output.contains("Allowed failures: 0"));
        assert!(output.contains("Failure messages:"));
        assert!(output.contains("case-1 contains forbidden hinted term 'matt mullenweg'"));
        assert!(!output.contains("Allowed-failure cases:"));
    }

    #[test]
    fn parse_qmd_collection_path_reads_show_output() {
        let output = r#"Collection: minutes
  Path:     /Users/you/meetings
  Pattern:  **/*.md
  Include:  yes (default)
"#;

        assert_eq!(
            parse_qmd_collection_path(output),
            Some(PathBuf::from("/Users/you/meetings"))
        );
    }

    #[test]
    fn cleanup_live_capture_state_clears_pid_metadata_and_notes() {
        with_temp_home(|_| {
            minutes_core::pid::create().unwrap();
            minutes_core::pid::write_recording_metadata(CaptureMode::Meeting).unwrap();
            minutes_core::notes::save_context("pricing review").unwrap();
            minutes_core::notes::add_note("remember to ask about budget").unwrap();

            cleanup_live_capture_state();

            assert!(!minutes_core::pid::pid_path().exists());
            assert!(!minutes_core::pid::recording_meta_path().exists());
            assert!(!minutes_core::notes::recording_start_path().exists());
            assert!(minutes_core::notes::read_context().is_none());
            assert!(minutes_core::notes::read_notes().is_none());
        });
    }

    #[test]
    fn failed_capture_without_audio_clears_session_sidecars() {
        with_temp_home(|_| {
            minutes_core::pid::create().unwrap();
            minutes_core::pid::write_recording_metadata(CaptureMode::Meeting).unwrap();
            minutes_core::notes::save_recording_start().unwrap();
            minutes_core::notes::save_context("pricing review").unwrap();
            minutes_core::notes::add_note("remember to ask about budget").unwrap();
            minutes_core::notes::save_consent(
                Some(minutes_core::markdown::ConsentBasis::VerbalAllParties),
                Some("recording with consent"),
            )
            .unwrap();

            assert!(!cleanup_failed_capture_state());

            assert!(!minutes_core::pid::pid_path().exists());
            assert!(!minutes_core::pid::recording_meta_path().exists());
            assert!(!minutes_core::notes::recording_start_path().exists());
            assert!(!minutes_core::notes::consent_path().exists());
            assert!(minutes_core::notes::read_context().is_none());
            assert!(minutes_core::notes::read_notes().is_none());
        });
    }

    #[test]
    fn failed_capture_with_audio_keeps_session_sidecars_for_recovery() {
        with_temp_home(|_| {
            minutes_core::pid::create().unwrap();
            minutes_core::pid::write_recording_metadata(CaptureMode::Meeting).unwrap();
            minutes_core::notes::save_recording_start().unwrap();
            minutes_core::notes::save_context("pricing review").unwrap();
            minutes_core::notes::add_note("remember to ask about budget").unwrap();
            minutes_core::notes::save_consent(
                Some(minutes_core::markdown::ConsentBasis::VerbalAllParties),
                Some("recording with consent"),
            )
            .unwrap();
            std::fs::create_dir_all(minutes_core::config::Config::minutes_dir()).unwrap();
            std::fs::write(minutes_core::pid::current_wav_path(), vec![1u8; 4096]).unwrap();

            assert!(cleanup_failed_capture_state());

            assert!(!minutes_core::pid::pid_path().exists());
            assert!(minutes_core::pid::recording_meta_path().exists());
            assert!(minutes_core::notes::recording_start_path().exists());
            assert!(minutes_core::notes::consent_path().exists());
            assert_eq!(
                minutes_core::notes::read_context().as_deref(),
                Some("pricing review")
            );
            assert!(minutes_core::notes::read_notes().is_some());
        });
    }

    #[test]
    fn resolve_recording_device_overrides_uses_single_cli_source() {
        let mut config = Config::default();
        resolve_recording_device_overrides(&mut config, &[String::from("Yeti Nano")], None, false)
            .expect("single source should map to recording.device");
        assert_eq!(config.recording.device.as_deref(), Some("Yeti Nano"));
        assert!(config.recording.sources.is_none());
    }

    #[test]
    fn resolve_recording_device_overrides_maps_dual_cli_sources() {
        let mut config = Config::default();
        resolve_recording_device_overrides(
            &mut config,
            &[String::from("Mic"), String::from("BlackHole 2ch")],
            None,
            false,
        )
        .expect("dual CLI sources should map to recording.sources");
        let sources = config
            .recording
            .sources
            .expect("dual sources should remain configured");
        assert_eq!(sources.voice.as_deref(), Some("Mic"));
        assert_eq!(sources.call.as_deref(), Some("BlackHole 2ch"));
        assert!(config.recording.device.is_none());
    }

    #[test]
    fn resolve_recording_device_overrides_preserves_dual_config_sources() {
        let mut config = Config::default();
        config.recording.sources = Some(minutes_core::config::SourcesConfig {
            voice: Some("Mic".into()),
            call: Some("BlackHole 2ch".into()),
        });

        resolve_recording_device_overrides(&mut config, &[], None, false)
            .expect("dual config sources should remain intact");
        let sources = config
            .recording
            .sources
            .expect("dual config should remain configured");
        assert_eq!(sources.voice.as_deref(), Some("Mic"));
        assert_eq!(sources.call.as_deref(), Some("BlackHole 2ch"));
    }

    #[test]
    fn resolve_recording_device_overrides_allows_explicit_device_to_win() {
        let mut config = Config::default();
        config.recording.sources = Some(minutes_core::config::SourcesConfig {
            voice: Some("Mic".into()),
            call: Some("BlackHole 2ch".into()),
        });

        resolve_recording_device_overrides(&mut config, &[], Some("USB Mic".into()), false)
            .expect("explicit --device should override config sources");
        assert_eq!(config.recording.device.as_deref(), Some("USB Mic"));
        assert!(config.recording.sources.is_none());
    }

    #[test]
    fn resolve_recording_device_overrides_normalizes_decorated_explicit_device() {
        let mut config = Config::default();
        resolve_recording_device_overrides(
            &mut config,
            &[],
            Some("Ground Control (16000Hz, 1 ch)".into()),
            false,
        )
        .expect("decorated --device value should normalize");
        assert_eq!(config.recording.device.as_deref(), Some("Ground Control"));
    }

    #[test]
    fn resolve_recording_device_overrides_uses_single_voice_config_source() {
        let mut config = Config::default();
        config.recording.sources = Some(minutes_core::config::SourcesConfig {
            voice: Some("Built-in Microphone".into()),
            call: None,
        });

        resolve_recording_device_overrides(&mut config, &[], None, false)
            .expect("single voice source should map to recording.device");
        assert_eq!(
            config.recording.device.as_deref(),
            Some("Built-in Microphone")
        );
        assert!(config.recording.sources.is_none());
    }

    #[test]
    fn cmd_delete_archives_meeting_to_archive_dir() {
        with_temp_home(|dir| {
            let meetings = dir.join("meetings");
            std::fs::create_dir_all(&meetings).unwrap();
            let md = meetings.join("2026-04-01-test.md");
            std::fs::write(
                &md,
                "---\ntitle: Test\ntype: meeting\ndate: 2026-04-01T12:00:00Z\nsensitivity: normal\n---\nContent",
            )
            .unwrap();
            let wav = meetings.join("2026-04-01-test.wav");
            std::fs::write(&wav, b"fake audio").unwrap();

            let config = Config {
                output_dir: meetings.clone(),
                ..Config::default()
            };

            // Archive (soft delete)
            cmd_delete("2026-04-01-test", false, false, &config).unwrap();
            assert!(!md.exists(), "md should be moved");
            assert!(
                meetings.join("archive/2026-04-01-test.md").exists(),
                "md should be in archive"
            );
            assert!(wav.exists(), "wav should remain without --with-audio");
        });
    }

    #[test]
    fn cmd_delete_slug_can_archive_restricted_meeting() {
        with_temp_home(|dir| {
            let _policy = set_cli_restricted_policy(None);
            let meetings = dir.join("meetings");
            std::fs::create_dir_all(&meetings).unwrap();
            let md = meetings.join("2026-04-01-private.md");
            std::fs::write(
                &md,
                "---\ntitle: Private\ntype: meeting\ndate: 2026-04-01T12:00:00Z\nsensitivity: restricted\n---\nPrivate content",
            )
            .unwrap();
            let config = Config {
                output_dir: meetings.clone(),
                ..Config::default()
            };

            cmd_delete("2026-04-01-private", false, false, &config).unwrap();

            assert!(!md.exists());
            assert!(meetings.join("archive/2026-04-01-private.md").exists());
        });
    }

    #[cfg(unix)]
    #[test]
    fn cmd_delete_force_rejects_in_root_symlink_without_touching_target() {
        use std::os::unix::fs::symlink;

        with_temp_home(|dir| {
            let meetings = dir.join("meetings");
            std::fs::create_dir_all(&meetings).unwrap();
            let target = meetings.join("real.md");
            std::fs::write(
                &target,
                "---\ntitle: Real\ntype: meeting\ndate: 2026-04-01T12:00:00Z\n---\nDO-NOT-DELETE-CANARY",
            )
            .unwrap();
            let alias = meetings.join("alias.md");
            symlink(&target, &alias).unwrap();
            let config = Config {
                output_dir: meetings,
                ..Config::default()
            };

            assert!(cmd_delete(alias.to_str().unwrap(), false, true, &config).is_err());
            assert!(target.exists());
            assert!(std::fs::read_to_string(&target)
                .unwrap()
                .contains("DO-NOT-DELETE-CANARY"));
            assert!(alias.symlink_metadata().unwrap().file_type().is_symlink());
        });
    }

    #[test]
    fn cmd_delete_archive_collision_leaves_source_group_intact() {
        with_temp_home(|dir| {
            let meetings = dir.join("meetings");
            let archive = meetings.join("archive");
            std::fs::create_dir_all(&archive).unwrap();
            let meeting = meetings.join("collision.md");
            let audio = meetings.join("collision.wav");
            std::fs::write(
                &meeting,
                "---\ntitle: Collision\ntype: meeting\ndate: 2026-04-01T12:00:00Z\n---\nSOURCE-CANARY",
            )
            .unwrap();
            std::fs::write(&audio, b"SOURCE-AUDIO-CANARY").unwrap();
            std::fs::write(archive.join("collision.wav"), b"ARCHIVE-CANARY").unwrap();
            let config = Config {
                output_dir: meetings.clone(),
                ..Config::default()
            };

            assert!(cmd_delete("collision", true, false, &config).is_err());
            assert!(meeting.exists());
            assert_eq!(std::fs::read(&audio).unwrap(), b"SOURCE-AUDIO-CANARY");
            assert!(!archive.join("collision.md").exists());
            assert_eq!(
                std::fs::read(archive.join("collision.wav")).unwrap(),
                b"ARCHIVE-CANARY"
            );
        });
    }

    #[test]
    fn cmd_delete_retracts_knowledge_without_waiting_for_another_ingest() {
        with_temp_home(|dir| {
            let meetings = dir.join("meetings");
            let knowledge = dir.join("knowledge");
            std::fs::create_dir_all(&meetings).unwrap();
            let md = meetings.join("2026-04-01-derived.md");
            std::fs::write(
                &md,
                "---\ntitle: Derived\ntype: meeting\ndate: 2026-04-01T12:00:00Z\nduration: 30m\nattendees: [Alex Kim]\naction_items:\n  - assignee: Alex Kim\n    task: DELETE-DERIVATIVE-CANARY\n    status: open\ndecisions: []\nintents: []\n---\n\nNotes\n",
            )
            .unwrap();
            let config = Config {
                output_dir: meetings.clone(),
                knowledge: minutes_core::config::KnowledgeConfig {
                    enabled: true,
                    path: knowledge.clone(),
                    adapter: "wiki".into(),
                    ..Default::default()
                },
                ..Config::default()
            };
            minutes_core::knowledge::ingest_file(&md, &config).unwrap();
            let profile = knowledge.join("people/alex-kim.md");
            assert!(std::fs::read_to_string(&profile)
                .unwrap()
                .contains("DELETE-DERIVATIVE-CANARY"));

            cmd_delete("2026-04-01-derived", false, false, &config).unwrap();
            let remaining = std::fs::read_to_string(&profile).unwrap_or_default();
            assert!(!remaining.contains("DELETE-DERIVATIVE-CANARY"));
            assert!(
                !knowledge.join("log.md").exists()
                    || !std::fs::read_to_string(knowledge.join("log.md"))
                        .unwrap()
                        .contains("Derived")
            );
        });
    }

    #[test]
    fn cmd_delete_archives_all_audio_artifacts_with_with_audio() {
        with_temp_home(|dir| {
            let meetings = dir.join("meetings");
            std::fs::create_dir_all(&meetings).unwrap();
            let md = meetings.join("2026-04-01-artifacts.md");
            std::fs::write(
                &md,
                "---\ntitle: Artifacts\ntype: meeting\ndate: 2026-04-01T12:00:00Z\nsensitivity: normal\n---\nContent",
            )
            .unwrap();
            let wav = meetings.join("2026-04-01-artifacts.wav");
            std::fs::write(&wav, b"fake audio").unwrap();
            let voice = meetings.join("2026-04-01-artifacts.voice.wav");
            std::fs::write(&voice, b"fake voice stem").unwrap();
            let system = meetings.join("2026-04-01-artifacts.system.wav");
            std::fs::write(&system, b"fake system stem").unwrap();
            let embeddings = meetings.join(".2026-04-01-artifacts.embeddings");
            std::fs::write(&embeddings, b"{\"Speaker 1\":[0.1,0.2]}").unwrap();

            let config = Config {
                output_dir: meetings.clone(),
                ..Config::default()
            };

            cmd_delete("2026-04-01-artifacts", true, false, &config).unwrap();
            assert!(!md.exists(), "md should be moved");
            assert!(
                meetings.join("archive/2026-04-01-artifacts.md").exists(),
                "md should be in archive"
            );
            assert!(!wav.exists(), "merged wav should be moved");
            assert!(!voice.exists(), "voice stem should be moved");
            assert!(!system.exists(), "system stem should be moved");
            assert!(!embeddings.exists(), "embeddings sidecar should be moved");
            assert!(
                meetings.join("archive/2026-04-01-artifacts.wav").exists(),
                "merged wav should be archived"
            );
            assert!(
                meetings
                    .join("archive/2026-04-01-artifacts.voice.wav")
                    .exists(),
                "voice stem should be archived"
            );
            assert!(
                meetings
                    .join("archive/2026-04-01-artifacts.system.wav")
                    .exists(),
                "system stem should be archived"
            );
            assert!(
                meetings
                    .join("archive/.2026-04-01-artifacts.embeddings")
                    .exists(),
                "embeddings sidecar should be archived"
            );
        });
    }

    #[test]
    fn cmd_delete_force_permanently_removes() {
        with_temp_home(|dir| {
            let meetings = dir.join("meetings");
            std::fs::create_dir_all(&meetings).unwrap();
            let md = meetings.join("2026-04-01-force.md");
            std::fs::write(
                &md,
                "---\ntitle: Force\ntype: meeting\ndate: 2026-04-01T12:00:00Z\nsensitivity: normal\n---\nContent",
            )
            .unwrap();
            let wav = meetings.join("2026-04-01-force.wav");
            std::fs::write(&wav, b"fake audio").unwrap();
            let voice = meetings.join("2026-04-01-force.voice.wav");
            std::fs::write(&voice, b"fake voice stem").unwrap();
            let system = meetings.join("2026-04-01-force.system.wav");
            std::fs::write(&system, b"fake system stem").unwrap();
            let embeddings = meetings.join(".2026-04-01-force.embeddings");
            std::fs::write(&embeddings, b"{\"Speaker 1\":[0.1,0.2]}").unwrap();

            let config = Config {
                output_dir: meetings.clone(),
                ..Config::default()
            };

            cmd_delete("2026-04-01-force", true, true, &config).unwrap();
            assert!(!md.exists(), "md should be gone");
            assert!(
                !wav.exists(),
                "wav should be gone with --with-audio --force"
            );
            assert!(!voice.exists(), "voice stem should be gone");
            assert!(!system.exists(), "system stem should be gone");
            assert!(!embeddings.exists(), "embeddings sidecar should be gone");
            assert!(
                !meetings.join("archive/2026-04-01-force.md").exists(),
                "nothing in archive for force delete"
            );
        });
    }

    #[test]
    fn parse_retention_days_accepts_day_suffixes() {
        assert_eq!(parse_retention_days("30").unwrap(), 30);
        assert_eq!(parse_retention_days("14d").unwrap(), 14);
        assert_eq!(parse_retention_days("7 days").unwrap(), 7);
    }

    #[test]
    fn cmd_cleanup_apply_removes_only_expired_audio_candidates() {
        with_temp_home(|dir| {
            let meetings = dir.join("meetings");
            std::fs::create_dir_all(&meetings).unwrap();
            let old_md = meetings.join("old.md");
            std::fs::write(
                &old_md,
                "---\ntitle: Old\ntype: meeting\ndate: 2026-04-01T09:00:00-07:00\nduration: 5m\n---\n\nOld",
            )
            .unwrap();
            let old_wav = meetings.join("old.wav");
            std::fs::write(&old_wav, b"old audio").unwrap();

            let pinned_md = meetings.join("pinned.md");
            std::fs::write(
                &pinned_md,
                "---\ntitle: Pinned\ntype: meeting\ndate: 2026-04-01T09:00:00-07:00\nduration: 5m\naudio_retention: pinned\n---\n\nPinned",
            )
            .unwrap();
            let pinned_wav = meetings.join("pinned.wav");
            std::fs::write(&pinned_wav, b"pinned audio").unwrap();

            let config = Config {
                output_dir: meetings.clone(),
                ..Config::default()
            };

            cmd_cleanup(true, Some("0d"), true, &config).unwrap();

            assert!(old_md.exists(), "cleanup must not delete markdown");
            assert!(
                !old_wav.exists(),
                "expired unpinned audio should be removed"
            );
            assert!(pinned_md.exists(), "pinned markdown remains");
            assert!(pinned_wav.exists(), "pinned audio should be kept");
        });
    }

    #[test]
    fn setup_demo_installs_five_mcp_fixture_meetings_idempotently() {
        with_temp_home(|_| {
            let demo_dir = Config::minutes_dir().join("demo");

            let first = demo_data::install_mcp_demo_fixtures(&demo_dir).unwrap();
            assert_eq!(first.total_fixtures, 5);
            assert_eq!(first.updated_fixtures, 5);

            let files = std::fs::read_dir(&demo_dir)
                .unwrap()
                .filter_map(|entry| entry.ok())
                .filter(|entry| entry.path().extension().and_then(|ext| ext.to_str()) == Some("md"))
                .count();
            assert_eq!(files, 5);

            let one_fixture =
                std::fs::read_to_string(demo_dir.join("2026-02-28-pricing-strategy.md")).unwrap();
            assert!(one_fixture.contains("minutes_demo: true"));

            let second = demo_data::install_mcp_demo_fixtures(&demo_dir).unwrap();
            assert_eq!(second.total_fixtures, 5);
            assert_eq!(second.updated_fixtures, 0);
        });
    }

    /// #1001 fixed the Ctrl-C abort in #998 by skipping C++ static teardown on
    /// every interrupt path. #1008 then reverted all four call sites without
    /// mentioning it, because it was built on a stale copy of this file, and
    /// nothing caught the revert: `exit_without_cxx_teardown` is `pub`, so its
    /// disappearance from here raised no dead-code warning, and no test named
    /// the call sites. The reporter of #998 kept crashing against a `main` that
    /// had quietly lost its own fix.
    ///
    /// A plain `exit()` here runs `__cxa_finalize`, which tears down ggml's
    /// Metal device while an interrupted transcription may still hold a live
    /// whisper context, and the process dies on SIGABRT instead of exiting.
    ///
    /// Works on lines rather than byte offsets: slicing a byte window out of
    /// UTF-8 source panics if the edge lands mid-character, and this file has
    /// plenty of non-ASCII in its strings.
    #[test]
    fn every_interrupt_path_skips_cxx_teardown() {
        let source = std::fs::read_to_string(format!("{}/src/main.rs", env!("CARGO_MANIFEST_DIR")))
            .expect("failed to read main.rs");
        let lines: Vec<&str> = source.lines().collect();

        // Needles built from halves so they never appear whole in this file.
        // Spelled literally, the guard matches its own source and fails on
        // itself, which is how the first draft of this test behaved.
        let force_quit = format!(
            "{}{}",
            "InterruptAction::ForceExit(code) = ", "handle_graceful_interrupt("
        );
        let watch_banner = format!("{}{}", "Stopping ", "watcher...");
        let safe_exit = format!("{}{}", "exit_without_", "cxx_teardown");
        let plain_exit = format!("{}{}", "std::process::", "exit(");

        // Asserting the exact count, not just "some", is the point. A rename
        // or a reshaped handler that stops matching would otherwise drop a
        // call site out of this guard silently, which is the same way #1008
        // removed them in the first place.
        let force_quit_sites: Vec<usize> = lines
            .iter()
            .enumerate()
            .filter(|(_, line)| line.contains(force_quit.as_str()))
            .map(|(i, _)| i)
            .collect();
        assert_eq!(
            force_quit_sites.len(),
            3,
            "expected three force-quit interrupt paths (record, dictate, live transcript); \
             the shape changed, so update this guard deliberately rather than deleting it"
        );

        let watch_sites: Vec<usize> = lines
            .iter()
            .enumerate()
            .filter(|(_, line)| line.contains(watch_banner.as_str()))
            .map(|(i, _)| i)
            .collect();
        assert_eq!(
            watch_sites.len(),
            1,
            "expected exactly one watch interrupt handler; update this guard"
        );

        // Every one of the four reaches the teardown-skipping exit, and does
        // not reach a plain exit on the way there.
        for site in force_quit_sites.into_iter().chain(watch_sites) {
            let window = &lines[site..lines.len().min(site + 20)];
            let safe = window.iter().position(|l| l.contains(safe_exit.as_str()));
            let plain = window.iter().position(|l| l.contains(plain_exit.as_str()));
            match (safe, plain) {
                (Some(_), None) => {}
                (Some(s), Some(p)) if s < p => {}
                _ => panic!(
                    "the interrupt path at line {} does not reach {} first; a plain exit here \
                     runs C++ static destructors while a whisper context may still be live (#998)",
                    site + 1,
                    safe_exit
                ),
            }
        }
    }

    #[test]
    fn graceful_interrupt_requests_shutdown_before_force_exit() {
        let stop = AtomicBool::new(false);
        let shutdowns = AtomicUsize::new(0);

        let first = handle_graceful_interrupt_with_shutdown(&stop, "Stopping...", || {
            shutdowns.fetch_add(1, Ordering::Relaxed);
        });
        assert_eq!(first, InterruptAction::Continue);
        assert!(stop.load(Ordering::Relaxed));
        assert_eq!(shutdowns.load(Ordering::Relaxed), 1);

        let second = handle_graceful_interrupt_with_shutdown(&stop, "Stopping...", || {
            shutdowns.fetch_add(1, Ordering::Relaxed);
        });
        assert_eq!(second, InterruptAction::ForceExit(1));
        assert_eq!(shutdowns.load(Ordering::Relaxed), 2);
    }

    #[test]
    fn transcribe_subcommand_parses_minimal_args() {
        let parsed = parse_cli(["minutes", "transcribe", "/tmp/audio.wav"])
            .expect("transcribe must parse with only a file path");
        match parsed.command {
            Commands::Transcribe {
                path,
                json,
                language,
                diarize,
                doubt,
            } => {
                assert_eq!(path, PathBuf::from("/tmp/audio.wav"));
                assert!(!json);
                assert!(language.is_none());
                assert!(!diarize);
                assert!(!doubt);
            }
            _ => panic!("expected Transcribe variant"),
        }
    }

    #[test]
    fn process_authorized_proof_is_hidden_atomic_and_does_not_change_visible_args() {
        use clap::CommandFactory;

        let help = parse_cli(["minutes", "process", "--help"])
            .err()
            .expect("process help exits through clap")
            .to_string();
        assert!(!help.contains("authorized-input"));

        // CommandFactory builds the same large debug parser as parse_cli.
        // Keep this inspection on the established #884 test stack as well.
        let command = std::thread::Builder::new()
            .name("cli-command-test".into())
            .stack_size(16 * 1024 * 1024)
            .spawn(Cli::command)
            .expect("spawn cli command thread")
            .join()
            .expect("cli command thread panicked");
        let process = command
            .find_subcommand("process")
            .expect("process subcommand exists");
        let visible_ids: Vec<String> = process
            .get_arguments()
            .filter(|argument| !argument.is_hide_set() && argument.get_id() != "help")
            .map(|argument| argument.get_id().to_string())
            .collect();
        assert_eq!(visible_ids.len(), 6);
        assert_eq!(
            visible_ids,
            [
                "path",
                "content_type",
                "note",
                "title",
                "language",
                "template"
            ]
        );

        let minimal = parse_cli(["minutes", "process", "/tmp/audio.wav"])
            .expect("ordinary process invocation remains unchanged");
        assert!(matches!(
            minimal.command,
            Commands::Process(args)
                if args.authorized_input_fd.is_none()
                    && args.authorized_input_bytes.is_none()
                    && args.authorized_input_format.is_none()
        ));

        assert!(parse_cli([
            "minutes",
            "process",
            "/tmp/audio.wav",
            "--authorized-input-fd",
            "3"
        ])
        .is_err());

        let authorized = parse_cli([
            "minutes",
            "process",
            "authorized-input.wav",
            "--authorized-input-fd",
            "3",
            "--authorized-input-bytes",
            "42",
            "--authorized-input-format",
            "wav",
        ])
        .expect("complete hidden proof must parse");
        assert!(matches!(
            authorized.command,
            Commands::Process(args)
                if args.authorized_input_fd == Some(3)
                    && args.authorized_input_bytes == Some(42)
                    && args.authorized_input_format.as_deref() == Some("wav")
        ));
    }

    #[test]
    fn copilot_start_parses_goal_and_surface() {
        let parsed = parse_cli([
            "minutes",
            "copilot",
            "start",
            "--goal",
            "land the decision",
            "--surface",
            "stdout",
            "--mode",
            "decision",
        ])
        .expect("copilot start must parse its portable surface");
        match parsed.command {
            Commands::Copilot {
                action:
                    CopilotAction::Start {
                        goal,
                        surface,
                        mode,
                        live,
                    },
            } => {
                assert_eq!(goal, "land the decision");
                assert_eq!(surface.as_deref(), Some("stdout"));
                assert_eq!(mode.as_deref(), Some("decision"));
                assert!(!live);
            }
            _ => panic!("expected Copilot Start variant"),
        }
    }

    #[test]
    fn copilot_start_requires_goal() {
        assert!(parse_cli(["minutes", "copilot", "start"]).is_err());
    }

    #[test]
    fn direct_copilot_provider_hosts_require_agent_readiness() {
        assert!(copilot_action_hosts_agent_provider(&CopilotAction::Start {
            goal: "land the decision".into(),
            surface: None,
            mode: None,
            live: false,
        }));
        assert!(copilot_action_hosts_agent_provider(&CopilotAction::Eval {
            fixtures: None,
            model: Some("qwen3.5:4b-mlx".into()),
            accelerated: true,
            json: true,
        }));
        assert!(!copilot_action_hosts_agent_provider(&CopilotAction::Eval {
            fixtures: None,
            model: None,
            accelerated: true,
            json: true,
        }));
        assert!(copilot_action_hosts_agent_provider(&CopilotAction::Resume));
        assert!(copilot_action_hosts_agent_provider(&CopilotAction::Setup {
            model: None,
            retune: false,
        }));
        assert!(!copilot_action_hosts_agent_provider(
            &CopilotAction::Status { json: true }
        ));
        assert!(!copilot_action_hosts_agent_provider(&CopilotAction::Stop));
        assert!(!copilot_action_hosts_agent_provider(&CopilotAction::Pause));

        let provider_invoked = std::cell::Cell::new(false);
        let error = activate_agent_provider_if_ready(
            || Err("PATH-FREE-READINESS-BLOCK".into()),
            || {
                provider_invoked.set(true);
                Ok(())
            },
        )
        .unwrap_err();
        assert!(!provider_invoked.get());
        assert_eq!(error.to_string(), "PATH-FREE-READINESS-BLOCK");
    }

    #[test]
    fn copilot_status_json_flag_parses_without_hosting_a_provider() {
        let parsed = parse_cli(["minutes", "copilot", "status", "--json"])
            .expect("copilot status JSON bridge must remain callable");
        let Commands::Copilot { action } = parsed.command else {
            panic!("expected copilot command");
        };
        assert!(matches!(&action, CopilotAction::Status { json: true }));
        assert!(!copilot_action_hosts_agent_provider(&action));
    }

    #[test]
    fn copilot_feedback_parses_explicit_rating() {
        let parsed = parse_cli([
            "minutes",
            "copilot",
            "feedback",
            "--nudge-id",
            "nudge-7-2",
            "--rating",
            "not-helpful",
        ])
        .expect("copilot feedback flags must parse");
        match parsed.command {
            Commands::Copilot {
                action: CopilotAction::Feedback { nudge_id, rating },
            } => {
                assert_eq!(nudge_id, "nudge-7-2");
                assert_eq!(rating, "not-helpful");
            }
            _ => panic!("expected Copilot Feedback variant"),
        }
    }

    #[test]
    fn copilot_eval_parses_deterministic_suite_options() {
        let parsed = parse_cli([
            "minutes",
            "copilot",
            "eval",
            "--fixtures",
            "/tmp/copilot-fixtures",
            "--model",
            "qwen3.5:4b-mlx",
            "--accelerated",
            "--json",
        ])
        .expect("copilot eval flags must parse");
        match parsed.command {
            Commands::Copilot {
                action:
                    CopilotAction::Eval {
                        fixtures,
                        model,
                        accelerated,
                        json,
                    },
            } => {
                assert_eq!(fixtures, Some(PathBuf::from("/tmp/copilot-fixtures")));
                assert_eq!(model.as_deref(), Some("qwen3.5:4b-mlx"));
                assert!(accelerated);
                assert!(json);
            }
            _ => panic!("expected Copilot Eval variant"),
        }
    }

    #[test]
    fn coach_model_eval_scoring_helpers_are_deterministic() {
        use minutes_core::copilot::eval::OpportunityLabel;
        use minutes_core::copilot::{NudgeDraft, NudgeKind, OpportunityKind};

        assert_eq!(model_eval_percentile(&[40, 10, 30, 20], 0.50), Some(20));
        assert_eq!(model_eval_percentile(&[40, 10, 30, 20], 0.95), Some(40));
        assert_eq!(model_eval_percentile(&[], 0.50), None);
        assert_eq!(model_eval_rate(0, 0).rate, 1.0);

        let labels = vec![OpportunityLabel {
            id: "pricing-owner".into(),
            start_ms: 500,
            end_ms: 2_000,
            kind: Some(NudgeKind::Ask),
            match_any: vec!["finance approver".into(), "pricing owner".into()],
        }];
        let draft = NudgeDraft {
            kind: NudgeKind::Ask,
            text: "Who is the finance approver for this offer?".into(),
            source_chip: "transcript".into(),
            opportunity: OpportunityKind::Decision,
            confidence: 92,
        };
        assert_eq!(
            match_model_eval_opportunity(&labels, 1_200, &draft),
            Some("pricing-owner")
        );
        assert_eq!(match_model_eval_opportunity(&labels, 2_500, &draft), None);
    }

    #[cfg(feature = "whisper")]
    #[test]
    fn transcript_text_output_names_the_disabled_sidecar_instead_of_waiting() {
        use minutes_core::copilot::RelayDraftState;
        use minutes_core::live_transcript::LiveTranscriptDisabled;

        // Sidecar off: the relay still runs final-only, so `active` is true.
        let line = current_speech_summary_line(
            true,
            RelayDraftState::Unsupported,
            Some(LiveTranscriptDisabled::RecordingSidecarConfig),
        )
        .unwrap();
        assert!(line.contains("live transcript off for this recording"));
        assert!(line.contains("live_transcript.recording_sidecar = false"));
        assert!(!line.contains("finalized transcript only"));

        assert_eq!(
            current_speech_summary_line(true, RelayDraftState::Unsupported, None).as_deref(),
            Some("[current speech: finalized transcript only]")
        );
        assert_eq!(
            current_speech_summary_line(true, RelayDraftState::None, None),
            None
        );
        assert_eq!(
            current_speech_summary_line(false, RelayDraftState::Unavailable, None),
            None
        );
    }

    #[cfg(feature = "whisper")]
    #[test]
    fn copilot_evidence_mode_uses_runtime_resolved_live_backend() {
        let mut config = Config::default();
        assert_eq!(
            copilot_evidence_mode(true, true, &config),
            minutes_core::copilot::CopilotEvidenceMode::FinalOnly
        );

        config.live_transcript.backend = "parakeet".into();
        assert_eq!(
            copilot_evidence_mode(true, false, &config),
            minutes_core::copilot::CopilotEvidenceMode::InProcessPartials
        );

        config.live_transcript.backend = "apple-speech".into();
        assert_eq!(
            copilot_evidence_mode(true, false, &config),
            minutes_core::copilot::CopilotEvidenceMode::InProcessPartials
        );

        config.live_transcript.backend = "whisper".into();
        assert_eq!(
            copilot_evidence_mode(true, false, &config),
            minutes_core::copilot::CopilotEvidenceMode::InProcessPartials
        );
    }

    #[cfg(not(feature = "whisper"))]
    #[test]
    fn copilot_evidence_mode_is_final_only_without_compiled_live_backend() {
        let mut config = Config::default();
        config.live_transcript.backend = "whisper".into();
        assert_eq!(
            copilot_evidence_mode(true, false, &config),
            minutes_core::copilot::CopilotEvidenceMode::FinalOnly
        );
    }

    #[test]
    fn coach_alias_exposes_one_command_setup() {
        let parsed = parse_cli(["minutes", "coach", "setup"])
            .expect("the plain-language Coach setup command must parse");
        assert!(matches!(
            parsed.command,
            Commands::Copilot {
                action: CopilotAction::Setup {
                    model: None,
                    retune: false
                }
            }
        ));
    }

    #[test]
    fn assistant_deny_blocks_every_direct_meeting_command_before_side_effects() {
        with_temp_home(|home| {
            let _policy = set_cli_restricted_policy(Some("deny"));
            let meetings = home.join("meetings");
            std::fs::create_dir_all(&meetings).unwrap();
            let restricted = meetings.join("restricted.md");
            let original = direct_policy_meeting("Private Direct Path", "restricted");
            std::fs::write(&restricted, &original).unwrap();
            let normal = meetings.join("normal.md");
            let normal_original = direct_policy_meeting("Normal Batch Peer", "normal").replace(
                "[SPEAKER_1 0:00] DIRECT_POLICY_CANARY",
                "[0:00] Repeated clean-all canary\n[0:03] Repeated clean-all canary\n[0:06] Repeated clean-all canary\n[0:09] Distinct content",
            );
            std::fs::write(&normal, &normal_original).unwrap();
            let config = Config {
                output_dir: meetings.clone(),
                ..Config::default()
            };

            for error in [
                cmd_note("injected note", Some(&restricted), &config).unwrap_err(),
                cmd_clean(restricted.to_str().unwrap(), true, &config).unwrap_err(),
                cmd_redo_speaker_mapping(
                    restricted.to_str().unwrap(),
                    true,
                    Some("none".into()),
                    true,
                    &config,
                )
                .unwrap_err(),
                cmd_vocabulary_suggest(&restricted, true, &config).unwrap_err(),
                cmd_confirm(
                    &restricted,
                    Some("SPEAKER_1"),
                    Some("Injected"),
                    false,
                    &config,
                )
                .unwrap_err(),
                cmd_delete(restricted.to_str().unwrap(), true, true, &config).unwrap_err(),
                cmd_paths(true, &config).unwrap_err(),
                cmd_storage(true, &config).unwrap_err(),
                cmd_cleanup(true, None, true, &config).unwrap_err(),
                cmd_logs(false, 10).unwrap_err(),
                cmd_enroll(Some(&restricted), 1, &config).unwrap_err(),
                cmd_voices(true, true).unwrap_err(),
            ] {
                let rendered = error.to_string();
                assert!(rendered.contains("active assistant policy"));
                assert!(!rendered.contains("DIRECT_POLICY_CANARY"));
                assert!(!rendered.contains("Private Person"));
            }

            assert_eq!(std::fs::read_to_string(&restricted).unwrap(), original);
            assert!(!restricted.with_extension("md.bak").exists());
            assert!(!meetings.join("archive").join("restricted.md").exists());

            let batch_error = cmd_clean("all", true, &config).unwrap_err();
            assert!(batch_error.to_string().contains("active assistant policy"));
            assert_eq!(std::fs::read_to_string(&normal).unwrap(), normal_original);
            assert!(!normal.with_extension("md.bak").exists());
        });
    }

    #[test]
    fn assistant_note_never_mutates_an_active_sensitive_session() {
        with_temp_home(|_home| {
            let _policy = set_cli_restricted_policy(Some("deny"));
            let session = minutes_core::sensitive::start(Some("Private session")).unwrap();
            assert!(session.markers.is_empty());
            let events_path = Config::minutes_dir().join("events.jsonl");
            assert!(!events_path.exists());

            let error =
                cmd_note("AGENT_SENSITIVE_MARKER_CANARY", None, &Config::default()).unwrap_err();
            assert!(error.to_string().contains("user-authored markers only"));
            let after = minutes_core::sensitive::active_session().unwrap();
            assert_eq!(after.id, session.id);
            assert!(after.markers.is_empty());
            assert!(!events_path.exists());
            assert!(
                !std::fs::read_to_string(minutes_core::sensitive::session_path())
                    .unwrap()
                    .contains("AGENT_SENSITIVE_MARKER_CANARY")
            );
        });
    }

    #[test]
    fn assistant_operational_projections_never_serialize_content_or_paths() {
        let status = minutes_core::pid::RecordingStatus {
            recording: true,
            processing: true,
            processing_stage: Some("PRIVATE_STATUS_STAGE_CANARY".into()),
            recording_mode: Some(CaptureMode::Meeting),
            processing_title: Some("PRIVATE_STATUS_TITLE_CANARY".into()),
            processing_job_id: Some("PRIVATE_STATUS_JOB_CANARY".into()),
            processing_job_count: 1,
            pid: Some(123),
            duration_secs: Some(42.0),
            wav_path: Some("/private/PRIVATE_STATUS_WAV_CANARY.wav".into()),
        };
        let status_wire = assistant_safe_status(&status).to_string();
        assert_eq!(
            assistant_safe_processing_stage(Some("Transcribing meeting")),
            Some("Transcribing")
        );
        for canary in [
            "PRIVATE_STATUS_TITLE_CANARY",
            "PRIVATE_STATUS_JOB_CANARY",
            "PRIVATE_STATUS_STAGE_CANARY",
            "PRIVATE_STATUS_WAV_CANARY",
            "/private/",
        ] {
            assert!(!status_wire.contains(canary));
        }

        let mut job: minutes_core::jobs::ProcessingJob = serde_json::from_value(json!({
            "id": "job-20260721010101001-123-0",
            "mode": "meeting",
            "content_type": "meeting",
            "title": "PRIVATE_JOB_TITLE_CANARY",
            "audio_path": "/private/PRIVATE_JOB_AUDIO_CANARY.wav",
            "output_path": "/private/PRIVATE_JOB_OUTPUT_CANARY.md",
            "state": "transcribing",
            "created_at": "2026-07-21T01:01:01Z",
            "user_notes": "PRIVATE_JOB_NOTE_CANARY",
            "error": "PRIVATE_JOB_ERROR_CANARY"
        }))
        .unwrap();
        let job_wire = serde_json::to_string(&assistant_safe_jobs(&[job.clone()])).unwrap();
        assert!(job_wire.contains("job-20260721010101001-123-0"));
        for canary in [
            "PRIVATE_JOB_TITLE_CANARY",
            "PRIVATE_JOB_AUDIO_CANARY",
            "PRIVATE_JOB_OUTPUT_CANARY",
            "PRIVATE_JOB_NOTE_CANARY",
            "PRIVATE_JOB_ERROR_CANARY",
            "/private/",
        ] {
            assert!(!job_wire.contains(canary));
        }

        job.id = "job-PRIVATE_JOB_ID_CANARY".into();
        let malformed_job_wire = serde_json::to_string(&assistant_safe_jobs(&[job])).unwrap();
        assert!(malformed_job_wire.contains("\"id\":\"job-1\""));
        assert!(!malformed_job_wire.contains("PRIVATE_JOB_ID_CANARY"));
    }

    #[test]
    fn assistant_event_stream_never_observes_sensitive_activity() {
        with_temp_home(|_home| {
            let _policy = set_cli_restricted_policy(Some("deny"));
            let error_before = cmd_events(10, None, None, false, None, &Config::default())
                .unwrap_err()
                .to_string();

            minutes_core::events::append_event_strict(
                minutes_core::events::MinutesEvent::SensitiveMarker {
                    session_id: "FILTER_ORACLE_SESSION_CANARY".into(),
                    text: "FILTER_ORACLE_TEXT_CANARY".into(),
                },
            )
            .unwrap();
            minutes_core::events::append_event_strict(
                minutes_core::events::MinutesEvent::SensitivityOverride {
                    surface: "FILTER_ORACLE_OVERRIDE_CANARY".into(),
                    query: None,
                },
            )
            .unwrap();

            for result in [
                cmd_events(10, None, None, false, None, &Config::default()),
                cmd_events(
                    10,
                    Some("sensitive.marker".into()),
                    None,
                    false,
                    None,
                    &Config::default(),
                ),
                cmd_events(10, None, Some("1h".into()), false, None, &Config::default()),
                cmd_events(
                    10,
                    None,
                    Some("1h".into()),
                    false,
                    Some(42),
                    &Config::default(),
                ),
                cmd_events(10, None, None, true, None, &Config::default()),
            ] {
                let error = result.unwrap_err().to_string();
                assert_eq!(error, error_before);
                assert!(error.contains("unavailable under the active assistant policy"));
            }
        });
    }

    #[test]
    fn direct_meeting_boundary_preserves_human_restricted_access() {
        with_temp_home(|home| {
            let _policy = set_cli_restricted_policy(None);
            let meetings = home.join("meetings");
            std::fs::create_dir_all(&meetings).unwrap();
            let restricted = meetings.join("restricted.md");
            std::fs::write(
                &restricted,
                direct_policy_meeting("Human Restricted Access", "restricted"),
            )
            .unwrap();
            let config = Config {
                output_dir: meetings,
                ..Config::default()
            };

            assert!(read_direct_meeting(&restricted, &config).is_ok());
            cmd_note("human-authored restricted note", Some(&restricted), &config).unwrap();
            assert!(std::fs::read_to_string(&restricted)
                .unwrap()
                .contains("human-authored restricted note"));
        });
    }

    #[test]
    fn confirm_save_voice_refuses_legacy_unbound_embedding_sidecars() {
        with_temp_home(|home| {
            let _policy = set_cli_restricted_policy(None);
            let meetings = home.join("meetings");
            std::fs::create_dir_all(&meetings).unwrap();
            let meeting = meetings.join("normal.md");
            std::fs::write(&meeting, direct_policy_meeting("Normal Voice", "normal")).unwrap();
            let sidecar = minutes_core::voice::meeting_embeddings_sidecar_path(&meeting);
            std::fs::write(&sidecar, "PRIVATE_UNBOUND_EMBEDDING_CANARY").unwrap();
            let config = Config {
                output_dir: meetings,
                ..Config::default()
            };

            let error = cmd_confirm(
                &meeting,
                Some("SPEAKER_1"),
                Some("Synthetic Person"),
                true,
                &config,
            )
            .unwrap_err();
            assert!(error.to_string().contains("cannot trust legacy"));
            assert_eq!(
                std::fs::read_to_string(&sidecar).unwrap(),
                "PRIVATE_UNBOUND_EMBEDDING_CANARY"
            );
        });
    }

    fn linked_context_session(
        meeting: &Path,
        started_at: chrono::DateTime<Local>,
    ) -> minutes_core::context_store::ContextSession {
        let session = minutes_core::context_store::start_capture_session(
            minutes_core::pid::CaptureMode::Meeting,
            Some("Context policy test".into()),
            started_at,
        )
        .unwrap();
        minutes_core::context_store::mark_capture_session_complete(
            &session.id,
            meeting,
            None,
            ContentType::Meeting,
            Some(started_at),
            json!({}),
        )
        .unwrap();
        minutes_core::context_store::get_session(&session.id)
            .unwrap()
            .unwrap()
    }

    #[test]
    fn assistant_context_requires_one_normal_exact_markdown_link() {
        with_temp_home(|home| {
            let _policy = set_cli_restricted_policy(Some("deny"));
            let meetings = home.join("meetings");
            std::fs::create_dir_all(&meetings).unwrap();
            let normal = meetings.join("normal.md");
            let restricted = meetings.join("restricted.md");
            let second = meetings.join("second.md");
            std::fs::write(
                &normal,
                direct_policy_meeting("Normal Context", "normal")
                    .replace("DIRECT_POLICY_CANARY", "normal context canary"),
            )
            .unwrap();
            std::fs::write(
                &restricted,
                direct_policy_meeting("Restricted Context", "restricted"),
            )
            .unwrap();
            std::fs::write(&second, direct_policy_meeting("Second Context", "normal")).unwrap();
            let normal = normal.canonicalize().unwrap();
            let restricted = restricted.canonicalize().unwrap();
            let second = second.canonicalize().unwrap();
            let config = Config {
                output_dir: meetings,
                ..Config::default()
            };

            let started_at = Local::now();
            let normal_session = linked_context_session(&normal, started_at);
            let restricted_session =
                linked_context_session(&restricted, started_at + chrono::Duration::seconds(1));

            let authorized = authorize_context_source(&normal_session, Some(&normal), &config)
                .unwrap()
                .unwrap();
            assert_eq!(authorized.session_id, normal_session.id);
            assert_eq!(authorized.receipt.path, normal.display().to_string());
            assert_eq!(
                authorized.receipt.sha256,
                minutes_core::policy_fs::content_sha256_hex(authorized.source.content.as_bytes())
            );

            let restricted_error =
                authorize_context_source(&restricted_session, Some(&restricted), &config)
                    .err()
                    .expect("restricted context source must fail closed");
            assert!(restricted_error
                .to_string()
                .contains("active assistant policy"));

            let mismatched =
                resolve_context_session(Some(&normal_session.id), Some(&restricted)).unwrap_err();
            assert!(mismatched
                .to_string()
                .contains("does not match the linked meeting path"));

            let missing_path = cmd_context_search("canary", None, 10, true, &config).unwrap_err();
            assert!(missing_path.to_string().contains("require an exact linked"));

            minutes_core::context_store::mark_capture_session_complete(
                &normal_session.id,
                &second,
                None,
                ContentType::Meeting,
                Some(started_at + chrono::Duration::seconds(2)),
                json!({}),
            )
            .unwrap();
            let ambiguous = authorize_context_source(&normal_session, Some(&normal), &config)
                .err()
                .expect("a context session with two meeting links must fail closed");
            assert!(ambiguous
                .to_string()
                .contains("exactly one authorized meeting source"));
        });
    }

    #[test]
    fn context_search_parses_an_explicit_source_path() {
        let parsed = parse_cli([
            "minutes",
            "context",
            "search",
            "pricing",
            "--path",
            "/tmp/meeting.md",
            "--json",
        ])
        .expect("context search must accept the exact linked meeting path");
        assert!(matches!(
            parsed.command,
            Commands::Context {
                action: ContextAction::Search {
                    query,
                    path: Some(path),
                    json: true,
                    ..
                }
            } if query == "pricing" && path.as_path() == Path::new("/tmp/meeting.md")
        ));
    }

    #[test]
    fn assistant_context_final_fence_rejects_normal_to_restricted_transition() {
        with_temp_home(|home| {
            let _policy = set_cli_restricted_policy(Some("deny"));
            let meetings = home.join("meetings");
            std::fs::create_dir_all(&meetings).unwrap();
            let meeting = meetings.join("normal.md");
            std::fs::write(&meeting, direct_policy_meeting("Context Fence", "normal")).unwrap();
            let meeting = meeting.canonicalize().unwrap();
            let config = Config {
                output_dir: meetings,
                ..Config::default()
            };
            let session = linked_context_session(&meeting, Local::now());
            let authorized = authorize_context_source(&session, Some(&meeting), &config)
                .unwrap()
                .unwrap();

            std::fs::write(
                &meeting,
                direct_policy_meeting("Context Fence", "restricted"),
            )
            .unwrap();
            let error = reauthorize_context_source_exact(Some(&authorized), &config).unwrap_err();
            assert!(error.to_string().contains("active assistant policy"));
        });
    }

    #[test]
    fn assistant_context_rejects_same_path_replacement_after_session_link() {
        with_temp_home(|home| {
            let _policy = set_cli_restricted_policy(Some("deny"));
            let meetings = home.join("meetings");
            std::fs::create_dir_all(&meetings).unwrap();
            let meeting = meetings.join("same-path.md");
            let linked_content = direct_policy_meeting("Linked revision", "restricted");
            std::fs::write(&meeting, &linked_content).unwrap();
            let meeting = meeting.canonicalize().unwrap();
            let config = Config {
                output_dir: meetings,
                ..Config::default()
            };
            let session = linked_context_session(&meeting, Local::now());

            std::fs::write(
                &meeting,
                direct_policy_meeting("Replacement revision", "normal")
                    .replace("DIRECT_POLICY_CANARY", "replacement normal content"),
            )
            .unwrap();

            let errors = [
                cmd_context_status(Some(&session.id), Some(&meeting), true, &config).unwrap_err(),
                cmd_context_activity_summary(
                    Some(&session.id),
                    Some(&meeting),
                    None,
                    None,
                    true,
                    &config,
                )
                .unwrap_err(),
                cmd_context_search("replacement", Some(&meeting), 10, true, &config).unwrap_err(),
                cmd_context_get_moment(
                    Some(&session.id),
                    Some(&meeting),
                    None,
                    5,
                    5,
                    true,
                    &config,
                )
                .unwrap_err(),
                cmd_context_screen(Some(&session.id), Some(&meeting), None, 1, true, &config)
                    .unwrap_err(),
            ];
            for error in errors {
                let rendered = error.to_string();
                assert!(rendered.contains("exactly one authorized meeting source"));
                assert!(!rendered.contains("DIRECT_POLICY_CANARY"));
            }

            let legacy_session = minutes_core::context_store::start_capture_session(
                minutes_core::pid::CaptureMode::Meeting,
                Some("Legacy hashless context".into()),
                Local::now(),
            )
            .unwrap();
            minutes_core::context_store::upsert_link(
                &legacy_session.id,
                minutes_core::context_store::ContextLinkKind::MarkdownArtifact,
                &meeting.display().to_string(),
                json!({ "content_type": "meeting" }),
            )
            .unwrap();
            let error = authorize_context_source(&legacy_session, Some(&meeting), &config)
                .err()
                .expect("hashless legacy links must fail closed in assistant deny mode");
            assert!(error.to_string().contains("no trusted revision"));
        });
    }

    #[cfg(unix)]
    #[test]
    fn assistant_context_rejects_same_path_symlink_redirect() {
        with_temp_home(|home| {
            let _policy = set_cli_restricted_policy(Some("deny"));
            let meetings = home.join("meetings");
            std::fs::create_dir_all(&meetings).unwrap();
            let meeting = meetings.join("linked.md");
            let linked_content = direct_policy_meeting("Linked context", "normal")
                .replace("DIRECT_POLICY_CANARY", "same bytes at a different path");
            std::fs::write(&meeting, &linked_content).unwrap();
            let meeting = meeting.canonicalize().unwrap();
            let config = Config {
                output_dir: meetings.clone(),
                ..Config::default()
            };
            let session = linked_context_session(&meeting, Local::now());

            let displaced = meetings.join("linked-original.md");
            let replacement = meetings.join("replacement.md");
            std::fs::rename(&meeting, &displaced).unwrap();
            std::fs::write(&replacement, linked_content).unwrap();
            std::os::unix::fs::symlink(&replacement, &meeting).unwrap();

            let revision_error = markdown_source_revisions_for_session(&session.id).unwrap_err();
            assert!(revision_error
                .to_string()
                .contains("revision does not match its artifact"));
            let error = authorize_context_source(&session, Some(&meeting), &config)
                .err()
                .expect("a symlink redirect must not rewrite capture-time provenance");
            let rendered = error.to_string();
            assert!(
                rendered.contains("unavailable under the active assistant policy"),
                "unexpected denial: {rendered}"
            );
        });
    }

    #[test]
    fn export_never_reopens_a_source_after_its_final_policy_fence() {
        with_temp_home(|home| {
            let _policy = set_cli_restricted_policy(Some("deny"));
            let meetings = home.join("meetings");
            std::fs::create_dir_all(&meetings).unwrap();
            let meeting = meetings.join("normal.md");
            std::fs::write(&meeting, direct_policy_meeting("Export Fence", "normal")).unwrap();
            let output = home.join("export.csv");
            let config = Config {
                output_dir: meetings,
                ..Config::default()
            };

            let error = cmd_export_with_hook(None, Some(output.clone()), &config, |_, snapshot| {
                std::fs::write(
                    &snapshot.path,
                    direct_policy_meeting("Export Fence", "restricted")
                        .replace("duration: 30m", "duration: RESTRICTED_DURATION_CANARY"),
                )
                .unwrap();
            })
            .unwrap_err();
            assert!(error.to_string().contains("active assistant policy"));
            let emitted = std::fs::read_to_string(output).unwrap_or_default();
            assert!(!emitted.contains("RESTRICTED_DURATION_CANARY"));
            assert!(!emitted.contains("DIRECT_POLICY_CANARY"));
        });
    }

    #[test]
    fn assistant_deny_loads_existing_config_strictly() {
        with_temp_home(|_| {
            let _policy = set_cli_restricted_policy(Some("deny"));
            let path = Config::config_path();
            std::fs::create_dir_all(path.parent().unwrap()).unwrap();
            std::fs::write(path, "[malformed").unwrap();

            assert!(load_cli_config(false).is_err());
        });
    }

    #[test]
    fn copilot_alias_still_exposes_setup() {
        let parsed = parse_cli(["minutes", "copilot", "setup"])
            .expect("the existing Copilot setup command must keep parsing");
        assert!(matches!(
            parsed.command,
            Commands::Copilot {
                action: CopilotAction::Setup {
                    model: None,
                    retune: false
                }
            }
        ));
    }

    #[test]
    fn coach_setup_parses_model_and_retune_controls() {
        let forced = parse_cli([
            "minutes",
            "coach",
            "setup",
            "--model",
            "custom/coach:latest",
        ])
        .unwrap();
        assert!(matches!(
            forced.command,
            Commands::Copilot {
                action: CopilotAction::Setup {
                    model: Some(ref model),
                    retune: false
                }
            } if model == "custom/coach:latest"
        ));

        let retune = parse_cli(["minutes", "coach", "setup", "--retune"]).unwrap();
        assert!(matches!(
            retune.command,
            Commands::Copilot {
                action: CopilotAction::Setup {
                    model: None,
                    retune: true
                }
            }
        ));
        assert!(parse_cli([
            "minutes",
            "coach",
            "setup",
            "--retune",
            "--model",
            "qwen3.5:4b"
        ])
        .is_err());
    }

    #[test]
    fn coach_setup_override_detection_preserves_only_explicit_custom_models() {
        let mut config = Config::default();
        assert_eq!(
            configured_copilot_model_override(&config, None, false),
            None
        );

        config.copilot.fast_model = "llama3.2:latest".into();
        assert_eq!(
            configured_copilot_model_override(&config, None, false),
            None
        );

        config.copilot.fast_model = "gemma4:26b-mlx".into();
        assert_eq!(
            configured_copilot_model_override(&config, None, false),
            None
        );

        config.copilot.fast_model = "custom/coach:latest".into();
        assert_eq!(
            configured_copilot_model_override(&config, None, false).as_deref(),
            Some("custom/coach:latest")
        );
        assert_eq!(configured_copilot_model_override(&config, None, true), None);
        assert_eq!(
            configured_copilot_model_override(&config, Some("forced:tag"), false).as_deref(),
            Some("forced:tag")
        );
    }

    #[test]
    fn coach_hardware_parsers_are_deterministic() {
        assert_eq!(
            parse_linux_meminfo_bytes("MemTotal:       16384000 kB\nMemFree: 10 kB"),
            Some(16_777_216_000)
        );
        assert_eq!(parse_linux_meminfo_bytes("MemFree: 10 kB"), None);
        assert!(is_apple_silicon_brand("Apple M4 Max"));
        assert!(!is_apple_silicon_brand("Intel(R) Core(TM) i9"));
    }

    #[test]
    fn copilot_setup_decision_uses_mocked_probe_state_without_network() {
        let cases = [
            ((true, true, false, false), CopilotSetupAction::Ready),
            ((true, false, false, false), CopilotSetupAction::PullModel),
            ((false, false, false, true), CopilotSetupAction::StartOllama),
            (
                (false, false, true, false),
                CopilotSetupAction::InstallWithBrew,
            ),
            (
                (false, false, false, false),
                CopilotSetupAction::DownloadGuidance,
            ),
            ((false, true, true, true), CopilotSetupAction::StartOllama),
        ];

        for ((api_reachable, model_present, brew_present, cli_present), expected) in cases {
            assert_eq!(
                decide_copilot_setup(api_reachable, model_present, brew_present, cli_present,),
                expected
            );
        }
    }

    #[test]
    fn ollama_tags_detect_configured_model_and_latest_alias() {
        let models = parse_ollama_model_tags(
            r#"{
                "models": [
                    {"name": "llama3.2:latest", "model": "llama3.2:latest"},
                    {"name": "qwen3:4b", "model": "qwen3:4b"}
                ]
            }"#,
        )
        .unwrap();

        assert_eq!(models, ["llama3.2:latest", "qwen3:4b"]);
        assert!(ollama_model_is_present(&models, "llama3.2"));
        assert!(ollama_model_is_present(&models, "llama3.2:latest"));
        assert!(ollama_model_is_present(&models, "qwen3:4b"));
        assert!(!ollama_model_is_present(&models, "qwen3:8b"));
    }

    #[test]
    fn ollama_pull_progress_frames_parse_without_network() {
        let downloading: OllamaPullFrame =
            serde_json::from_str(r#"{"status":"pulling layers","completed":50,"total":100}"#)
                .unwrap();
        let success: OllamaPullFrame = serde_json::from_str(r#"{"status":"success"}"#).unwrap();

        assert_eq!(downloading.status, "pulling layers");
        assert_eq!(downloading.completed, Some(50));
        assert_eq!(downloading.total, Some(100));
        assert!(success.status.eq_ignore_ascii_case("success"));
        assert!(success.error.is_none());
    }

    #[test]
    fn ollama_download_guidance_is_plain_and_actionable() {
        let guidance = ollama_download_guidance();

        assert!(guidance.contains("free Ollama app"));
        assert!(guidance.contains("https://ollama.com/download"));
        assert!(guidance.contains("open it once"));
        assert!(guidance.contains("minutes coach setup"));
        assert!(!guidance.contains("Homebrew"));
        assert!(!guidance.contains("provider"));
        assert!(!guidance.contains("contract"));
    }

    #[test]
    fn copilot_start_with_no_local_model_returns_guided_setup_not_error() {
        let state = minutes_core::copilot::CopilotSetupNeeded::private_ai();
        let output = format_copilot_setup_needed(&state);

        assert!(output.contains("small on-device AI model"));
        assert!(output.contains("minutes coach setup"));
        assert!(output.contains("Then start Coach again"));
    }

    fn test_partial_nudge(
        session_epoch: u64,
        utterance_sequence: u64,
        revision: u64,
        text: &str,
    ) -> minutes_core::copilot::Nudge {
        use minutes_core::copilot::{
            BattleCard, CopilotRequest, CopilotUtterance, MeetingMode, NudgeDraft, NudgeKind,
            NudgePolicy, OpportunityKind, StrategyState, TranscriptUpdateKind,
        };

        let request = CopilotRequest {
            goal: "land the decision".into(),
            mode: MeetingMode::Generic,
            session_epoch,
            evidence_revision: revision,
            evidence_utterance_sequence: utterance_sequence,
            evidence_utterance_revision: revision,
            update_kind: TranscriptUpdateKind::Partial,
            utterances: vec![CopilotUtterance {
                utterance_sequence,
                revision,
                update_kind: TranscriptUpdateKind::Partial,
                source: "in-process-live".into(),
                text: text.into(),
                speaker: None,
                speaker_verified: false,
                offset_ms: 0,
                duration_ms: 10,
            }],
            battle_card: BattleCard::empty(),
            strategy_state: StrategyState::empty(),
        };
        NudgePolicy::new(12_000)
            .accept(
                NudgeDraft {
                    kind: NudgeKind::Say,
                    text: text.into(),
                    source_chip: "decision".into(),
                    opportunity: OpportunityKind::Decision,
                    confidence: 100,
                },
                &request,
                chrono::Utc::now(),
            )
            .unwrap()
    }

    #[test]
    fn producer_update_between_poll_and_render_suppresses_partial_nudge() {
        use minutes_core::live_partials::{
            channel, LivePartialEvent, PartialPublishOutcome, SupersessionReason,
        };

        let (mut publisher, mut subscriber) = channel(91, 2);
        publisher.begin_utterance(std::time::Instant::now());
        assert_eq!(
            publisher.try_publish("Approve".into(), 0),
            PartialPublishOutcome::Published
        );
        let LivePartialEvent::Partial(approve) = subscriber.try_recv().unwrap() else {
            panic!("first partial");
        };
        let approve_nudge = test_partial_nudge(
            approve.session_epoch,
            approve.utterance_sequence,
            approve.revision,
            &approve.text,
        );
        assert!(copilot_nudge_is_fresh_for_render(
            &approve_nudge,
            Some(&subscriber)
        ));

        // This arrives after runner polling but before the output write.
        assert_eq!(
            publisher.try_publish("Reject".into(), 1),
            PartialPublishOutcome::Published
        );
        assert!(!copilot_nudge_is_fresh_for_render(
            &approve_nudge,
            Some(&subscriber)
        ));

        let LivePartialEvent::Partial(reject) = subscriber.try_recv().unwrap() else {
            panic!("corrected partial");
        };
        let reject_nudge = test_partial_nudge(
            reject.session_epoch,
            reject.utterance_sequence,
            reject.revision,
            &reject.text,
        );
        publisher.supersede_current(SupersessionReason::Finalized);
        assert!(!copilot_nudge_is_fresh_for_render(
            &reject_nudge,
            Some(&subscriber)
        ));
    }

    struct PanickingNudgeSink;

    impl std::io::Write for PanickingNudgeSink {
        fn write(&mut self, _buf: &[u8]) -> std::io::Result<usize> {
            panic!("simulated broken pipe panic");
        }

        fn flush(&mut self) -> std::io::Result<()> {
            Ok(())
        }
    }

    #[test]
    fn capture_guard_finalizes_wav_when_nudge_sink_panics() {
        with_temp_home(|home| {
            let wav_path = home.join("copilot-live.wav");
            let stop = Arc::new(AtomicBool::new(false));
            let capture_stop = Arc::clone(&stop);
            let thread_path = wav_path.clone();
            let (finalized_tx, finalized_rx) = std::sync::mpsc::channel();
            let capture_thread = std::thread::spawn(move || {
                let spec = hound::WavSpec {
                    channels: 1,
                    sample_rate: 16_000,
                    bits_per_sample: 16,
                    sample_format: hound::SampleFormat::Int,
                };
                let mut writer = hound::WavWriter::create(&thread_path, spec).unwrap();
                writer.write_sample(1_i16).unwrap();
                while !capture_stop.load(Ordering::Acquire) {
                    std::thread::yield_now();
                }
                writer.write_sample(2_i16).unwrap();
                writer.finalize().unwrap();
                finalized_tx.send(()).unwrap();
            });

            let panic = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                let _capture_guard = LiveCaptureGuard::new(stop, Some(capture_thread));
                let nudge = test_partial_nudge(1, 1, 1, "Approve");
                let mut sink = PanickingNudgeSink;
                render_copilot_nudge_to(&nudge, "stdout", false, &mut sink).unwrap();
            }));
            assert!(panic.is_err());
            finalized_rx
                .recv_timeout(Duration::from_secs(1))
                .expect("capture guard must stop and join the WAV writer");
            let reader = hound::WavReader::open(&wav_path).expect("finalized WAV header");
            assert_eq!(reader.duration(), 2);
        });
    }

    #[test]
    fn restricted_history_context_is_not_rendered_by_copilot_hud() {
        use minutes_core::copilot::{
            BattleCard, CopilotRequest, CopilotUtterance, MeetingMode, NudgeDraft, NudgeKind,
            NudgePolicy, OpportunityKind, StrategyState, TranscriptUpdateKind,
        };

        const RESTRICTED_CANARY: &str = "RESTRICTED_BOARD_PRICING_CANARY";
        let request = CopilotRequest {
            goal: "Confirm public next steps".into(),
            mode: MeetingMode::Decision,
            session_epoch: 1,
            evidence_revision: 1,
            evidence_utterance_sequence: 1,
            evidence_utterance_revision: 1,
            update_kind: TranscriptUpdateKind::Final,
            utterances: vec![CopilotUtterance {
                utterance_sequence: 1,
                revision: 1,
                update_kind: TranscriptUpdateKind::Final,
                source: "live.utterance.final".into(),
                text: "Who owns the public follow-up?".into(),
                speaker: None,
                speaker_verified: false,
                offset_ms: 0,
                duration_ms: 100,
            }],
            // Even if an upstream caller accidentally retains hidden context,
            // the renderer receives only the policy-approved Nudge contract.
            battle_card: BattleCard {
                rendered: RESTRICTED_CANARY.into(),
                ..BattleCard::default()
            },
            strategy_state: StrategyState::empty(),
        };
        let nudge = NudgePolicy::new(12_000)
            .accept(
                NudgeDraft {
                    kind: NudgeKind::Ask,
                    text: "Ask who owns the public follow-up.".into(),
                    source_chip: "public owner".into(),
                    opportunity: OpportunityKind::NextStep,
                    confidence: 100,
                },
                &request,
                chrono::Utc::now(),
            )
            .unwrap();

        for (surface, terminal) in [("tui", true), ("tui", false), ("stdout", false)] {
            let mut output = Vec::new();
            render_copilot_nudge_to(&nudge, surface, terminal, &mut output).unwrap();
            let output = String::from_utf8(output).unwrap();
            assert!(output.contains("public"));
            assert!(!output.contains(RESTRICTED_CANARY));
        }
    }

    struct SaturatedCopilotModel {
        calls: AtomicUsize,
        started: std::sync::mpsc::Sender<u64>,
        release_first: Mutex<std::sync::mpsc::Receiver<()>>,
    }

    impl minutes_core::copilot::CopilotModel for SaturatedCopilotModel {
        fn provider_name(&self) -> &str {
            "test"
        }

        fn model_name(&self) -> &str {
            "saturated"
        }

        fn prewarm(&self) -> std::result::Result<(), minutes_core::copilot::ModelError> {
            Ok(())
        }

        fn stream_structured(
            &self,
            request: &minutes_core::copilot::CopilotRequest,
            _cancel: &minutes_core::copilot::CancelToken,
            _sink: &dyn minutes_core::copilot::ModelEventSink,
        ) -> std::result::Result<minutes_core::copilot::NudgeDraft, minutes_core::copilot::ModelError>
        {
            let call = self.calls.fetch_add(1, Ordering::SeqCst);
            self.started.send(request.evidence_revision).unwrap();
            if call == 0 {
                self.release_first
                    .lock()
                    .unwrap_or_else(|error| error.into_inner())
                    .recv()
                    .unwrap();
            }
            Ok(minutes_core::copilot::NudgeDraft {
                kind: minutes_core::copilot::NudgeKind::Hold,
                text: String::new(),
                source_chip: String::new(),
                opportunity: minutes_core::copilot::OpportunityKind::General,
                confidence: 100,
            })
        }

        fn health(&self) -> minutes_core::copilot::ModelHealth {
            minutes_core::copilot::ModelHealth {
                provider: "test".into(),
                model: "saturated".into(),
                status: minutes_core::copilot::ModelHealthStatus::Available,
                detail: "ok".into(),
                checked_ts: chrono::Utc::now(),
            }
        }
    }

    fn contention_request(
        session_epoch: u64,
        revision: u64,
    ) -> minutes_core::copilot::CopilotRequest {
        use minutes_core::copilot::{
            BattleCard, CopilotRequest, CopilotUtterance, MeetingMode, StrategyState,
            TranscriptUpdateKind,
        };

        CopilotRequest {
            goal: "Keep capture healthy".into(),
            mode: MeetingMode::Generic,
            session_epoch,
            evidence_revision: revision,
            evidence_utterance_sequence: revision,
            evidence_utterance_revision: 1,
            update_kind: TranscriptUpdateKind::Final,
            utterances: vec![CopilotUtterance {
                utterance_sequence: revision,
                revision: 1,
                update_kind: TranscriptUpdateKind::Final,
                source: "live.utterance.final".into(),
                text: format!("revision {revision}"),
                speaker: None,
                speaker_verified: false,
                offset_ms: revision,
                duration_ms: 1,
            }],
            battle_card: BattleCard::empty(),
            strategy_state: StrategyState::empty(),
        }
    }

    #[test]
    fn saturated_copilot_sheds_work_without_delaying_capture_finalization() {
        use minutes_core::copilot::{CopilotRunner, NudgePolicy, SubmitOutcome};

        with_temp_home(|home| {
            let wav_path = home.join("contention.wav");
            let capture_stop = Arc::new(AtomicBool::new(false));
            let capture_stop_worker = Arc::clone(&capture_stop);
            let capture_path = wav_path.clone();
            let (finalized_tx, finalized_rx) = std::sync::mpsc::channel();
            let capture_worker = std::thread::spawn(move || {
                let spec = hound::WavSpec {
                    channels: 1,
                    sample_rate: 16_000,
                    bits_per_sample: 16,
                    sample_format: hound::SampleFormat::Int,
                };
                let mut writer = hound::WavWriter::create(&capture_path, spec).unwrap();
                writer.write_sample(1_i16).unwrap();
                while !capture_stop_worker.load(Ordering::Acquire) {
                    std::thread::yield_now();
                }
                writer.write_sample(2_i16).unwrap();
                writer.finalize().unwrap();
                finalized_tx.send(()).unwrap();
            });

            let (started_tx, started_rx) = std::sync::mpsc::channel();
            let (release_tx, release_rx) = std::sync::mpsc::channel();
            let model = Arc::new(SaturatedCopilotModel {
                calls: AtomicUsize::new(0),
                started: started_tx,
                release_first: Mutex::new(release_rx),
            });
            let runner = CopilotRunner::start(model, NudgePolicy::new(12_000));
            let epoch = runner.session_epoch();
            assert_eq!(
                runner.submit(contention_request(epoch, 1)),
                SubmitOutcome::Queued
            );
            assert_eq!(started_rx.recv_timeout(Duration::from_secs(1)).unwrap(), 1);

            let submitted_at = std::time::Instant::now();
            let dropped = (2..=128)
                .filter(|revision| {
                    runner.submit(contention_request(epoch, *revision))
                        == SubmitOutcome::DroppedQueueFull
                })
                .count();
            assert!(dropped > 0, "copilot must shed work when its queue is full");
            assert!(
                submitted_at.elapsed() < Duration::from_secs(1),
                "nonblocking copilot submission must stay bounded under contention"
            );

            // The model is still blocked and its bounded queue is saturated.
            // Capture finalization owns no copilot lock or queue and completes
            // before the provider is released.
            capture_stop.store(true, Ordering::Release);
            finalized_rx
                .recv_timeout(Duration::from_secs(1))
                .expect("capture must finalize while copilot remains saturated");
            capture_worker.join().unwrap();
            assert_eq!(hound::WavReader::open(&wav_path).unwrap().duration(), 2);

            release_tx.send(()).unwrap();
            let retry_deadline = std::time::Instant::now() + Duration::from_secs(1);
            let mut revision = 129;
            let queued_revision = loop {
                let outcome = runner.submit(contention_request(epoch, revision));
                if matches!(
                    outcome,
                    SubmitOutcome::Queued | SubmitOutcome::CancelledOlderRequest
                ) {
                    break revision;
                }
                assert!(
                    std::time::Instant::now() < retry_deadline,
                    "copilot worker did not free its bounded queue"
                );
                revision += 1;
                std::thread::yield_now();
            };
            assert_eq!(
                started_rx.recv_timeout(Duration::from_secs(1)).unwrap(),
                queued_revision,
                "copilot worker should resume with fresh work after shedding saturation"
            );
            runner.stop();
        });
    }

    #[test]
    fn coach_user_surfaces_use_plain_language() {
        use minutes_core::copilot::{
            CopilotInputMode, CopilotSessionStatus, CopilotState, Nudge, NudgeKind,
        };

        let setup_output =
            format_copilot_setup_needed(&minutes_core::copilot::CopilotSetupNeeded::private_ai());
        let mut status = CopilotSessionStatus {
            active: true,
            goal: "Agree on next steps".into(),
            capture_attachment: "Coach is listening to the current recording.".into(),
            input_mode: CopilotInputMode::FinalOnly,
            ..Default::default()
        };
        status.health.state = CopilotState::Degraded;
        status.health.provider = "apple-fm".into();
        status.health.last_error = Some(
            "apple-fm provider failed at utterance epoch; ollama final_only fallback failed".into(),
        );
        let status_output = format_copilot_status(&status);
        let nudge = Nudge {
            v: 1,
            id: "nudge-1".into(),
            kind: NudgeKind::Ask,
            text: "Ask who owns the next step.".into(),
            source_chip: "next-step owner".into(),
            opportunity: minutes_core::copilot::OpportunityKind::General,
            confidence: 100,
            session_epoch: 1,
            evidence_revision: 42,
            evidence_utterance_sequence: 42,
            evidence_utterance_revision: 42,
            grounded_partial_utterance_sequence: None,
            grounded_partial_utterance_revision: None,
            update_kind: minutes_core::copilot::TranscriptUpdateKind::Final,
            created_ts: chrono::Utc::now(),
            ttl_ms: 12_000,
            supersedes: None,
        };
        let nudge_output = format_copilot_nudge(&nudge, false);
        let outputs = [setup_output, status_output.clone(), nudge_output];
        let forbidden = [
            "final_only",
            "auto-local",
            "apple-fm",
            "ollama",
            "contract v1",
            "provider",
            "utterance",
            "epoch",
        ];

        for output in outputs {
            let lower = output.to_ascii_lowercase();
            for term in forbidden {
                assert!(
                    !lower.contains(term),
                    "user-facing Coach output contains {term:?}: {output:?}"
                );
            }
        }
        assert!(status_output.contains("Coach status:"));
        assert!(status_output.contains("Coach will keep trying"));
        assert!(status_output.contains("Using your local AI model."));
        assert!(status_output.contains("Coaching on completed sentences (a bit slower)."));
    }

    #[test]
    fn copilot_status_json_is_versioned_and_content_free() {
        use minutes_core::copilot::{CopilotInputMode, CopilotSessionStatus, CopilotState};

        let mut status = CopilotSessionStatus {
            active: true,
            pid: Some(4321),
            goal: "PRIVATE-GOAL-CANARY".into(),
            surface: "stdout".into(),
            cursor: 42,
            capture_attachment: "/private/capture/PATH-CANARY".into(),
            provider_selection: "PRIVATE-PROVIDER-CANARY".into(),
            input_mode: CopilotInputMode::Realtime,
            ..Default::default()
        };
        status.health.state = CopilotState::Listening;
        status.health.provider = "PRIVATE-PROVIDER-CANARY".into();
        status.health.model = "PRIVATE-MODEL-CANARY".into();
        status.health.last_error = Some("PRIVATE-ERROR-CANARY".into());

        let value = serde_json::to_value(copilot_status_json(&status)).unwrap();
        assert_eq!(
            value,
            serde_json::json!({
                "schema_version": 1,
                "active": true,
                "state": "Listening",
                "pid": 4321,
                "surface": "stdout",
                "evidence_cursor": 42,
                "input_mode": "realtime",
                "setup_needed": false,
            })
        );
        let serialized = value.to_string();
        for canary in ["PRIVATE-", "PATH-CANARY", "capture"] {
            assert!(!serialized.contains(canary), "leaked canary: {canary}");
        }
    }

    #[test]
    fn active_copilot_stop_control_precedes_status_read() {
        let order = std::cell::RefCell::new(Vec::new());
        let active = request_copilot_stop_before_status(
            || {
                order.borrow_mut().push("stop");
                Ok(())
            },
            || {
                order.borrow_mut().push("status");
                minutes_core::copilot::CopilotSessionStatus {
                    active: true,
                    ..Default::default()
                }
            },
        )
        .unwrap();

        assert!(active, "the active-engine path must still issue stop");
        assert_eq!(order.borrow().as_slice(), ["stop", "status"]);
    }

    #[test]
    fn an_existing_model_is_kept_only_when_its_hash_matches() {
        let dir = tempfile::tempdir().unwrap();
        let model = dir.path().join("model.onnx");
        // SHA-256 of "abc".
        let abc = "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad";
        assert!(!keep_verified_model(&model, abc).unwrap());
        std::fs::write(&model, "abc").unwrap();
        assert!(keep_verified_model(&model, abc).unwrap());
        assert!(model.exists());
        std::fs::write(&model, "ab").unwrap();
        assert!(!keep_verified_model(&model, abc).unwrap());
        assert!(
            !model.exists(),
            "a broken download must not block a new one"
        );
    }

    #[test]
    fn wiki_header_says_when_the_scan_was_incomplete() {
        let mut wiki = minutes_core::wiki_lint::WikiLintReport {
            wiki_root: PathBuf::new(),
            meetings_dir: PathBuf::new(),
            files_scanned: 3,
            files_skipped: 0,
            meetings_indexed: 4000,
            scan_truncated: false,
            citations_found: 2,
            citations_verified: 2,
            errors: 0,
            warnings: 0,
            infos: 0,
            findings: Vec::new(),
        };
        assert!(!format_wiki_provenance_header(&wiki).contains("Incomplete"));
        wiki.scan_truncated = true;
        let header = format_wiki_provenance_header(&wiki);
        assert!(header.contains("Incomplete"), "{header}");
        assert!(header.contains("4000 newest"), "{header}");
    }

    #[test]
    fn clip_subcommand_parses_doubt_mode_without_range() {
        let parsed = parse_cli([
            "minutes",
            "clip",
            "2026-12-20-q4-review",
            "--doubt",
            "--cut",
            "--max",
            "4",
            "--json",
        ])
        .expect("clip --doubt must parse without a manual range");
        match parsed.command {
            Commands::Clip(args) => {
                assert_eq!(args.target, "2026-12-20-q4-review");
                assert!(args.range.is_none());
                assert!(args.doubt);
                assert!(args.cut);
                assert_eq!(args.max, 4);
                assert!(args.json);
            }
            _ => panic!("expected Clip variant"),
        }
    }

    #[test]
    fn transcribe_doubt_flag_emits_doubt_payload_only_when_requested() {
        let mut fixture = transcribe_render_fixture();
        fixture.segments[0].text = "Confirm $42,000 cap with Meridian Labs.".into();
        fixture.acoustic_confidence = vec![
            minutes_core::transcribe::SegmentAcousticConfidence {
                no_speech_prob: Some(0.10),
                min_word_prob: Some(0.45),
                low_confidence_words: vec![("Meridian".into(), 0.45)],
            },
            Default::default(),
            Default::default(),
        ];
        let config = Config::default();

        let without = format_transcribe_result_with_doubt(
            &fixture,
            true,
            false,
            false,
            "call.wav",
            None,
            &config,
            || None,
        )
        .unwrap();
        let v_without: serde_json::Value = serde_json::from_str(&without).unwrap();
        assert!(v_without["data"].get("doubt").is_none());

        let with = format_transcribe_result_with_doubt(
            &fixture,
            true,
            false,
            true,
            "call.wav",
            None,
            &config,
            || None,
        )
        .unwrap();
        let v_with: serde_json::Value = serde_json::from_str(&with).unwrap();
        assert_eq!(
            v_with["data"]["doubt"]["spans"].as_array().unwrap().len(),
            1
        );
        assert_eq!(v_with["data"]["doubt"]["spans"][0]["id"], "doubt-01");
    }

    #[test]
    fn transcribe_subcommand_parses_all_flags() {
        let parsed = parse_cli([
            "minutes",
            "transcribe",
            "/tmp/audio.wav",
            "--json",
            "--language",
            "en",
            "--diarize",
        ])
        .expect("transcribe must parse all flags");
        match parsed.command {
            Commands::Transcribe {
                path,
                json,
                language,
                diarize,
                doubt,
            } => {
                assert_eq!(path, PathBuf::from("/tmp/audio.wav"));
                assert!(json);
                assert_eq!(language.as_deref(), Some("en"));
                assert!(diarize);
                assert!(!doubt);
            }
            _ => panic!("expected Transcribe variant"),
        }
    }

    #[test]
    fn transcribe_output_uses_snake_case_duration() {
        let output = TranscribeOutput {
            text: "hello".to_string(),
            language: "en".to_string(),
            segments: vec![],
            duration_ms: 1234,
            doubt: None,
        };
        let json = serde_json::to_string(&output).unwrap();
        assert!(
            json.contains("\"duration_ms\""),
            "expected snake_case duration_ms, got: {}",
            json
        );
        assert!(
            !json.contains("durationMs"),
            "camelCase durationMs must not appear in output, got: {}",
            json
        );
    }

    #[test]
    fn transcribe_segment_omits_speaker_when_none() {
        let seg = TranscribeSegmentOutput {
            start: 0.0,
            end: 1.5,
            text: "hello".to_string(),
            speaker: None,
        };
        let json = serde_json::to_string(&seg).unwrap();
        assert!(
            !json.contains("speaker"),
            "speaker field must be omitted when None, got: {}",
            json
        );
    }

    fn transcribe_render_fixture() -> minutes_core::transcribe::TranscribeResult {
        use minutes_core::transcribe::{FilterStats, TranscribeResult, TranscriptSegment};
        TranscribeResult {
            text: "[0:00] First turn.\n[0:12] Second turn.\n[0:15] Unmatched.\n".into(),
            stats: FilterStats {
                audio_duration_secs: 17.0,
                ..Default::default()
            },
            segments: vec![
                TranscriptSegment {
                    start: 0.0,
                    end: 4.0,
                    text: "First turn.".into(),
                    words: Vec::new(),
                },
                TranscriptSegment {
                    start: 12.0,
                    end: 15.0,
                    text: "Second turn.".into(),
                    words: Vec::new(),
                },
                TranscriptSegment {
                    start: 15.0,
                    end: 17.0,
                    text: "Unmatched.".into(),
                    words: Vec::new(),
                },
            ],
            acoustic_confidence: Vec::new(),
            detected_language: Some("en".into()),
        }
    }

    #[test]
    fn transcribe_diarization_runs_in_text_and_json_with_matching_speakers() {
        use minutes_core::diarize::{DiarizationResult, SpeakerSegment};
        let result = transcribe_render_fixture();
        for output_json in [false, true] {
            let mut calls = 0;
            let output =
                format_transcribe_result(&result, output_json, true, &Config::default(), || {
                    calls += 1;
                    Some(DiarizationResult {
                        segments: vec![
                            SpeakerSegment {
                                start: 0.0,
                                end: 4.0,
                                speaker: "SPEAKER_1".into(),
                            },
                            SpeakerSegment {
                                start: 12.0,
                                end: 15.0,
                                speaker: "SPEAKER_2".into(),
                            },
                        ],
                        num_speakers: 2,
                        ..Default::default()
                    })
                })
                .unwrap();
            assert_eq!(calls, 1, "requested diarization must run in either format");
            if output_json {
                let json: serde_json::Value = serde_json::from_str(&output).unwrap();
                assert_eq!(json["data"]["segments"][0]["speaker"], "SPEAKER_1");
                assert_eq!(json["data"]["segments"][1]["speaker"], "SPEAKER_2");
                assert!(json["data"]["segments"][2].get("speaker").is_none());
                assert_eq!(json["data"]["duration_ms"], 17000);
            } else {
                assert_eq!(output, "[0:00] SPEAKER_1: First turn.\n[0:12] SPEAKER_2: Second turn.\n[0:15] Unmatched.");
            }
        }
    }

    #[test]
    fn transcribe_diarization_abstains_for_overlap_and_cross_speaker_intervals() {
        use minutes_core::diarize::{DiarizationResult, SpeakerSegment};
        let result = transcribe_render_fixture();
        for (second_start, first_end) in [(2.0, 3.0), (2.0, 2.0)] {
            for reverse in [false, true] {
                let mut segments = vec![
                    SpeakerSegment {
                        start: 0.0,
                        end: first_end,
                        speaker: "SPEAKER_1".into(),
                    },
                    SpeakerSegment {
                        start: second_start,
                        end: 4.0,
                        speaker: "SPEAKER_2".into(),
                    },
                ];
                if reverse {
                    segments.reverse();
                }
                for output_json in [false, true] {
                    let output = format_transcribe_result(
                        &result,
                        output_json,
                        true,
                        &Config::default(),
                        || {
                            Some(DiarizationResult {
                                segments: segments.clone(),
                                num_speakers: 2,
                                ..Default::default()
                            })
                        },
                    )
                    .unwrap();
                    if output_json {
                        let json: serde_json::Value = serde_json::from_str(&output).unwrap();
                        assert_eq!(json["data"]["segments"][0]["speaker"], "UNKNOWN");
                        assert_eq!(json["data"]["segments"][0]["text"], "First turn.");
                        assert!(json["data"]["segments"][2].get("speaker").is_none());
                    } else {
                        assert_eq!(
                            output,
                            "[0:00] UNKNOWN: First turn.\n[0:12] Second turn.\n[0:15] Unmatched."
                        );
                    }
                }
            }
        }
    }

    #[test]
    fn transcribe_interval_speaker_preserves_unique_support_and_abstention() {
        use minutes_core::diarize::SpeakerSegment;
        let segments = [
            SpeakerSegment {
                start: 2.0,
                end: 4.0,
                speaker: "A".into(),
            },
            SpeakerSegment {
                start: 0.0,
                end: 2.0,
                speaker: "A".into(),
            },
            SpeakerSegment {
                start: 4.0,
                end: 5.0,
                speaker: "B".into(),
            },
            SpeakerSegment {
                start: 6.0,
                end: 7.0,
                speaker: "UNKNOWN".into(),
            },
            SpeakerSegment {
                start: f64::NAN,
                end: 4.0,
                speaker: "invalid".into(),
            },
            SpeakerSegment {
                start: 1.0,
                end: 0.0,
                speaker: "invalid".into(),
            },
        ];
        assert_eq!(transcribe_interval_speaker(0.0, 4.0, &segments), Some("A"));
        assert_eq!(transcribe_interval_speaker(4.0, 5.0, &segments), Some("B"));
        assert_eq!(
            transcribe_interval_speaker(3.0, 5.0, &segments),
            Some("UNKNOWN")
        );
        assert_eq!(
            transcribe_interval_speaker(6.0, 7.0, &segments),
            Some("UNKNOWN")
        );
        assert_eq!(transcribe_interval_speaker(5.0, 6.0, &segments), None);
        for (start, end) in [
            (f64::NAN, 4.0),
            (0.0, f64::INFINITY),
            (2.0, 2.0),
            (-1.0, 2.0),
        ] {
            assert_eq!(transcribe_interval_speaker(start, end, &segments), None);
        }
    }

    #[test]
    fn enrollment_embedding_requires_one_consistent_speaker() {
        use minutes_core::diarize::DiarizationResult;
        let mut result = DiarizationResult {
            num_speakers: 1,
            ..Default::default()
        };
        result.speaker_embeddings.insert("A".into(), vec![1.0; 256]);
        assert_eq!(enrollment_embedding(&result).unwrap(), &[1.0; 256]);
        result.num_speakers = 2;
        assert!(enrollment_embedding(&result).is_err());
        result.num_speakers = 1;
        result.speaker_embeddings.insert("B".into(), vec![1.0; 256]);
        assert!(enrollment_embedding(&result).is_err());
        result.speaker_embeddings.clear();
        assert!(enrollment_embedding(&result).is_err());
        result.num_speakers = 0;
        assert!(enrollment_embedding(&result).is_err());
    }

    #[test]
    fn transcribe_without_diarization_preserves_text_and_skips_the_engine() {
        let result = transcribe_render_fixture();
        let output = format_transcribe_result(&result, false, false, &Config::default(), || {
            panic!("diarization was not requested")
        })
        .unwrap();
        assert_eq!(output, result.text.trim_end());
    }

    #[test]
    fn transcribe_unavailable_diarization_does_not_invent_speaker_labels() {
        let result = transcribe_render_fixture();
        let output =
            format_transcribe_result(&result, false, true, &Config::default(), || None).unwrap();
        assert_eq!(output, result.text.trim_end());
    }

    #[test]
    fn transcribe_without_timed_segments_preserves_text_after_requested_diarization() {
        let mut result = transcribe_render_fixture();
        result.segments.clear();
        let mut called = false;
        let output = format_transcribe_result(&result, false, true, &Config::default(), || {
            called = true;
            Some(Default::default())
        })
        .unwrap();
        assert!(called);
        assert_eq!(output, result.text.trim_end());
    }

    #[test]
    fn transcribe_diarize_splits_mid_segment_speaker_changes_with_word_timings() {
        let mut result = transcribe_render_fixture();
        result.segments = vec![minutes_core::transcribe::TranscriptSegment {
            start: 0.0,
            end: 4.0,
            text: "First speaker here. Second speaker replies.".into(),
            words: vec![
                minutes_core::word_timing::WordTiming {
                    start: 0.1,
                    end: 0.6,
                    text: "First".into(),
                },
                minutes_core::word_timing::WordTiming {
                    start: 0.6,
                    end: 1.2,
                    text: "speaker".into(),
                },
                minutes_core::word_timing::WordTiming {
                    start: 1.2,
                    end: 1.8,
                    text: "here.".into(),
                },
                minutes_core::word_timing::WordTiming {
                    start: 2.2,
                    end: 2.7,
                    text: "Second".into(),
                },
                minutes_core::word_timing::WordTiming {
                    start: 2.7,
                    end: 3.3,
                    text: "speaker".into(),
                },
                minutes_core::word_timing::WordTiming {
                    start: 3.3,
                    end: 3.9,
                    text: "replies.".into(),
                },
            ],
        }];
        let dr = || {
            Some(minutes_core::diarize::DiarizationResult {
                segments: vec![
                    minutes_core::diarize::SpeakerSegment {
                        speaker: "SPEAKER_0".into(),
                        start: 0.0,
                        end: 2.0,
                    },
                    minutes_core::diarize::SpeakerSegment {
                        speaker: "SPEAKER_1".into(),
                        start: 2.0,
                        end: 4.5,
                    },
                ],
                num_speakers: 2,
                ..Default::default()
            })
        };

        let text_out =
            format_transcribe_result(&result, false, true, &Config::default(), dr).unwrap();
        assert_eq!(
            text_out,
            "[0:00] SPEAKER_0: First speaker here.\n[0:02] SPEAKER_1: Second speaker replies."
        );

        let json_out =
            format_transcribe_result(&result, true, true, &Config::default(), dr).unwrap();
        let parsed: serde_json::Value = serde_json::from_str(&json_out).unwrap();
        let segs = parsed["data"]["segments"].as_array().unwrap();
        assert_eq!(segs.len(), 2);
        assert_eq!(segs[0]["speaker"], "SPEAKER_0");
        assert_eq!(segs[0]["text"], "First speaker here.");
        assert_eq!(segs[1]["speaker"], "SPEAKER_1");
        assert_eq!(segs[1]["text"], "Second speaker replies.");
    }

    #[cfg(unix)]
    mod dictate_owner {
        use super::*;

        fn args(list: &[&str]) -> Vec<String> {
            list.iter().map(|s| s.to_string()).collect()
        }

        #[test]
        fn requires_the_subcommand_after_flags() {
            // `-v` is the only global flag and takes no value, so the first
            // non-flag argument is always the subcommand.
            assert!(args_indicate_dictate(
                &args(&["minutes", "dictate"]),
                "minutes"
            ));
            assert!(args_indicate_dictate(
                &args(&[
                    "/usr/local/bin/minutes",
                    "-v",
                    "dictate",
                    "--delivery",
                    "clipboard"
                ]),
                "minutes"
            ));
            // Other subcommands — including a `dictate` option value — and
            // other binaries must never be signaled.
            assert!(!args_indicate_dictate(
                &args(&["minutes", "record"]),
                "minutes"
            ));
            assert!(!args_indicate_dictate(
                &args(&["minutes", "record", "--title", "dictate"]),
                "minutes"
            ));
            assert!(!args_indicate_dictate(
                &args(&["minutes-app", "dictate"]),
                "minutes"
            ));
            assert!(!args_indicate_dictate(&args(&[]), "minutes"));
        }

        #[test]
        fn own_pid_resolves_and_init_never_matches() {
            // The test process is our own executable: reading its cmdline
            // proves the /proc + ps plumbing resolves argv[0] to this binary.
            let own_name = own_exe_name().expect("current_exe must have a file name");
            let own = process_args(std::process::id()).expect("own cmdline must be readable");
            assert_eq!(
                std::path::Path::new(&own[0])
                    .file_name()
                    .map(|name| name.to_string_lossy()),
                Some(std::borrow::Cow::Borrowed(own_name.as_str()))
            );
            let expected = own[1..]
                .iter()
                .find(|arg| !arg.starts_with('-'))
                .is_some_and(|arg| arg == "dictate");
            assert_eq!(dictation_owner_is_cli(std::process::id()), expected);
            // PID 1 is init, never a `minutes dictate` process.
            assert!(!dictation_owner_is_cli(1));
        }
    }

    #[cfg(unix)]
    mod detached_spawn {
        use super::*;

        /// A "detached" child must outlive a kill of the caller's process
        /// group — the whole point of `spawn_detached` is surviving the
        /// invoking keybind job, so the child leads its own group.
        #[test]
        fn child_leads_its_own_process_group() {
            let mut child =
                spawn_detached(std::path::Path::new("/bin/sleep"), &["30"]).expect("spawn sleep");
            let pgid = unsafe { libc::getpgid(child.id() as i32) };
            assert_eq!(pgid, child.id() as i32);
            let _ = child.kill();
            let _ = child.wait();
        }
    }

    #[cfg(unix)]
    mod signal_stop {
        use super::*;
        use std::time::Duration;

        #[test]
        fn process_alive_distinguishes_running_from_dead() {
            assert!(process_alive(std::process::id()));
            let mut child = std::process::Command::new("/bin/sleep")
                .arg("30")
                .spawn()
                .expect("spawn sleep");
            assert!(process_alive(child.id()));
            child.kill().expect("kill sleep");
            child.wait().expect("reap sleep");
            assert!(!process_alive(child.id()));
        }

        #[test]
        fn wait_for_exit_returns_for_dead_pid_and_times_out_for_live() {
            let mut child = std::process::Command::new("/bin/sleep")
                .arg("30")
                .spawn()
                .expect("spawn sleep");
            child.kill().expect("kill sleep");
            child.wait().expect("reap sleep");
            // A reaped pid is already gone — no need to wait the full window.
            assert!(wait_for_exit(child.id(), Duration::from_millis(10)));
            assert!(!wait_for_exit(
                std::process::id(),
                Duration::from_millis(60)
            ));
        }
    }

    mod session_start {
        use super::*;
        use std::time::Duration;

        struct PendingChild(u32);
        impl SessionChild for PendingChild {
            fn try_exit(&mut self) -> std::io::Result<Option<std::process::ExitStatus>> {
                Ok(None)
            }

            fn id(&self) -> u32 {
                self.0
            }
        }

        fn test_pid_file(tag: &str) -> PathBuf {
            std::env::temp_dir().join(format!("minutes-test-{tag}-{}.pid", std::process::id()))
        }

        #[cfg(any(unix, windows))]
        #[test]
        fn queue_worker_startup_accepts_a_live_worker_or_clean_exit() {
            #[cfg(unix)]
            use std::os::unix::process::ExitStatusExt;
            #[cfg(windows)]
            use std::os::windows::process::ExitStatusExt;
            use std::process::ExitStatus;

            struct ExitedChild(ExitStatus);
            impl SessionChild for ExitedChild {
                fn try_exit(&mut self) -> std::io::Result<Option<ExitStatus>> {
                    Ok(Some(self.0))
                }

                fn id(&self) -> u32 {
                    std::process::id().wrapping_add(1)
                }
            }

            let dir = tempfile::tempdir().unwrap();
            let pid_path = dir.path().join("worker.pid");
            let timeout = Duration::ZERO;
            #[cfg(unix)]
            let failure = ExitStatus::from_raw(1 << 8);
            #[cfg(windows)]
            let failure = ExitStatus::from_raw(1);

            wait_for_queue_worker(
                &mut ExitedChild(ExitStatus::from_raw(0)),
                &pid_path,
                timeout,
            )
            .unwrap();
            let error =
                wait_for_queue_worker(&mut ExitedChild(failure), &pid_path, timeout).unwrap_err();
            assert!(error
                .to_string()
                .contains("queue worker exited during startup"));

            let _worker = minutes_core::pid::create_pid_guard(&pid_path).unwrap();
            wait_for_queue_worker(&mut ExitedChild(failure), &pid_path, timeout).unwrap();
        }

        /// `minutes record` in meeting mode probes system audio for ~5s before
        /// writing its PID file, so a live child with no file at the deadline
        /// must report still-starting — reporting failure here told compositor
        /// users the toggle broke, and a retry press then stopped the session.
        #[test]
        fn child_alive_past_deadline_reports_still_starting() {
            let outcome = wait_for_session(
                &mut PendingChild(std::process::id()),
                &test_pid_file("missing"),
                Duration::from_millis(120),
            )
            .unwrap();
            assert!(matches!(outcome, SessionStart::StillStarting));
            assert_eq!(
                outcome.message("Recording", "minutes toggle-recording"),
                "Recording is still starting."
            );
        }

        /// An active PID file owned by our child confirms startup; one owned
        /// by a different live process means another session won the race —
        /// our child will exit on the file lock, so report that, not success.
        #[cfg(unix)]
        #[test]
        fn ready_requires_the_childs_pid_not_a_foreign_session() {
            let mut owner = std::process::Command::new("/bin/sleep")
                .arg("30")
                .spawn()
                .expect("spawn sleep");
            let pid_path = test_pid_file("owned");
            std::fs::write(&pid_path, owner.id().to_string()).unwrap();

            let outcome = wait_for_session(
                &mut PendingChild(owner.id()),
                &pid_path,
                Duration::from_secs(1),
            )
            .unwrap();
            assert!(matches!(outcome, SessionStart::Ready));
            assert_eq!(
                outcome.message("Recording", "minutes toggle-recording"),
                "Recording started — run `minutes toggle-recording` again to stop."
            );

            let error = wait_for_session(
                &mut PendingChild(std::process::id()),
                &pid_path,
                Duration::from_secs(1),
            )
            .unwrap_err();
            assert!(error.to_string().contains("another session"));

            let _ = owner.kill();
            let _ = owner.wait();
            std::fs::remove_file(&pid_path).ok();
        }

        #[cfg(windows)]
        #[test]
        fn locked_pid_without_an_owner_is_still_starting() {
            let pid_path = test_pid_file("locked");
            let _guard = minutes_core::pid::create_pid_guard(&pid_path).unwrap();
            assert_eq!(
                minutes_core::pid::inspect_pid_file(&pid_path),
                minutes_core::pid::PidFileState::LockedAlive
            );
            let state = wait_for_session(
                &mut PendingChild(std::process::id()),
                &pid_path,
                Duration::ZERO,
            )
            .unwrap();
            assert!(matches!(state, SessionStart::StillStarting));
        }

        #[cfg(unix)]
        #[test]
        fn child_exit_during_startup_is_an_error() {
            use std::os::unix::process::ExitStatusExt;
            struct ExitedChild;
            impl SessionChild for ExitedChild {
                fn try_exit(&mut self) -> std::io::Result<Option<std::process::ExitStatus>> {
                    // Raw wait status for exit code 1.
                    Ok(Some(std::process::ExitStatus::from_raw(256)))
                }

                fn id(&self) -> u32 {
                    std::process::id()
                }
            }
            let error = wait_for_session(
                &mut ExitedChild,
                &test_pid_file("missing"),
                Duration::from_millis(50),
            )
            .unwrap_err();
            assert!(error.to_string().contains("exited during startup"));
        }
    }
}

// Frontmatter parsing is in minutes_core::markdown::{split_frontmatter, extract_field}

fn cmd_delete(meeting: &str, with_audio: bool, force: bool, config: &Config) -> Result<()> {
    // Human CLI sessions retain restricted archive/delete access, while
    // assistant children bind sensitivity and exact source bytes into the
    // same capability used for the destructive mutation.
    let candidate = if Path::new(meeting).exists() {
        PathBuf::from(meeting)
    } else {
        minutes_core::search::resolve_slug(meeting, config)
            .ok_or_else(|| anyhow::anyhow!("no meeting found matching: {}", meeting))?
    };
    let mutation = minutes_core::search::open_authorized_meeting_mutation(
        &candidate,
        config,
        assistant_policy_allows_restricted_content(),
    )
    .map_err(|_| anyhow::anyhow!("meeting is unavailable under the active assistant policy"))?;
    let md_path = mutation.path().to_path_buf();

    let title = md_path
        .file_stem()
        .unwrap_or_default()
        .to_string_lossy()
        .to_string();

    let audio_artifacts = minutes_core::capture::meeting_audio_artifact_paths(&md_path);
    let has_audio = audio_artifacts
        .iter()
        .any(|path| mutation.sibling_exists(path));
    let selected_audio = if with_audio {
        audio_artifacts
            .iter()
            .filter(|path| mutation.sibling_exists(path))
            .cloned()
            .collect::<Vec<_>>()
    } else {
        Vec::new()
    };

    let completion = if force {
        // Move the whole selected group into one inactive capability-bound
        // staging directory before any physical deletion. This makes source
        // retraction atomic from every live/agent-facing corpus surface.
        let staged = mutation.stage_delete_group(&selected_audio)?;
        let refresh = minutes_core::knowledge::refresh_after_source_change(&md_path, config);
        let finalize = staged.finalize();
        if refresh.is_err() {
            return Err(anyhow::anyhow!(
                "meeting source changed, but derived stores could not be safely refreshed ({})",
                minutes_core::knowledge::privacy_safe_source_scope(&md_path)
            ));
        }
        finalize?;
        for path in &selected_audio {
            eprintln!("Deleted audio artifact: {}", path.display());
        }
        format!("Deleted: {}", md_path.display())
    } else {
        // Preflight and move Markdown + selected audio as one rollback-capable
        // group, then retract derivatives exactly once.
        let (dest_md, dest_audio) = mutation.archive_group(&selected_audio)?;
        minutes_core::knowledge::refresh_after_source_change(&md_path, config).map_err(|_| {
            anyhow::anyhow!(
                "meeting source changed, but derived stores could not be safely refreshed ({})",
                minutes_core::knowledge::privacy_safe_source_scope(&md_path)
            )
        })?;
        for path in dest_audio {
            eprintln!("Archived audio artifact: {}", path.display());
        }
        format!("Archived: {} → {}", title, dest_md.display())
    };
    eprintln!("{completion}");

    if has_audio && !with_audio {
        eprintln!(
            "Note: audio artifacts still exist alongside {}. Use --with-audio to remove them.",
            md_path.display()
        );
    }

    Ok(())
}

fn cmd_schema() -> Result<()> {
    let schema = schemars::schema_for!(minutes_core::markdown::Frontmatter);
    let json = serde_json::to_string_pretty(&schema)?;
    println!("{}", json);
    Ok(())
}

fn cmd_get(
    slug_or_path: &str,
    json: bool,
    compact_json: bool,
    include_restricted: bool,
    config: &Config,
) -> Result<()> {
    // Accept either a slug ("2026-03-17-advisor-call") or a path to the
    // meeting markdown. MCP and Tauri pass paths; humans pass slugs. Paths —
    // whether absolute or relative to cwd — must resolve to a .md file
    // inside the configured meetings directory. The check happens via
    // `notes::validate_meeting_path`, which canonicalizes both sides and
    // rejects escapes (preventing `minutes get /etc/passwd.md` from
    // leaking arbitrary files).
    let path = if let Some(p) = minutes_core::search::resolve_slug(slug_or_path, config) {
        p
    } else {
        let candidate = std::path::PathBuf::from(slug_or_path);
        if !candidate.exists() {
            anyhow::bail!("no meeting found matching slug or path: {}", slug_or_path);
        }
        candidate
    };

    authorize_restricted_override(include_restricted, "cli.get")?;
    let authorized =
        minutes_core::search::read_authorized_meeting(&path, config, include_restricted)
            .map_err(|error| anyhow::anyhow!("{error}"))?;
    let path = authorized.path;
    let content = authorized.content;

    if !json {
        println!("{}", content);
        return Ok(());
    }

    // Structured JSON with overlays layered in. Raw body is preserved verbatim;
    // only speaker_map is rewritten to reflect sidecar confirmations. Agents
    // and UIs can apply the renaming to body lines themselves if they want to,
    // but the markdown on disk stays untouched.
    let (_, body) = minutes_core::markdown::split_frontmatter(&content);
    let mut frontmatter = authorized.frontmatter;

    let overlay_db = minutes_core::overlays::default_db_path();
    let confirmations = minutes_core::overlays::load_speaker_confirmations_for_source_at(
        &overlay_db,
        &path,
        content.as_bytes(),
    )
    .unwrap_or_default();
    let overlay_applied = !confirmations.is_empty();
    let overlay_source_sha256 = overlay_applied
        .then(|| minutes_core::overlays::speaker_overlay_source_sha256(content.as_bytes()));
    minutes_core::overlays::apply_speaker_confirmations(
        &mut frontmatter.speaker_map,
        &confirmations,
    );

    // Overlay enrichment is only publishable if the exact source bytes and
    // policy are still the snapshot that authorized this response.
    let reverified =
        minutes_core::search::read_authorized_meeting(&path, config, include_restricted)
            .map_err(|_| anyhow::anyhow!("meeting changed while preparing the response"))?;
    if reverified.path != path || reverified.content != content {
        anyhow::bail!("meeting changed while preparing the response");
    }

    let payload = serde_json::json!({
        "path": path.to_string_lossy(),
        "frontmatter": frontmatter,
        "body": body,
        "overlay_applied": overlay_applied,
        "overlay_source_sha256": overlay_source_sha256,
    });
    let payload = if compact_json {
        payload
    } else {
        let mut payload = payload;
        payload["raw_markdown"] = serde_json::Value::String(content);
        payload
    };
    println!("{}", serde_json::to_string_pretty(&payload)?);
    Ok(())
}

fn copilot_action_hosts_agent_provider(action: &CopilotAction) -> bool {
    matches!(
        action,
        CopilotAction::Start { .. } | CopilotAction::Resume | CopilotAction::Setup { .. }
    ) || matches!(
        action,
        CopilotAction::Eval { model: Some(model), .. } if !model.trim().is_empty()
    )
}

fn activate_agent_provider_if_ready<T>(
    readiness_check: impl FnOnce() -> std::result::Result<(), String>,
    activate: impl FnOnce() -> Result<T>,
) -> Result<T> {
    readiness_check().map_err(anyhow::Error::msg)?;
    activate()
}

fn cmd_copilot(
    action: CopilotAction,
    config: &mut Config,
    agent_trust_readiness: Option<&minutes_core::knowledge::AgentTrustReadiness>,
) -> Result<()> {
    if copilot_action_hosts_agent_provider(&action) {
        let readiness = agent_trust_readiness
            .ok_or_else(|| anyhow::anyhow!("agent trust readiness was not established"))?;
        return activate_agent_provider_if_ready(
            || readiness.require_ready(),
            || cmd_copilot_ready(action, config),
        );
    }
    cmd_copilot_ready(action, config)
}

fn cmd_copilot_ready(action: CopilotAction, config: &mut Config) -> Result<()> {
    match action {
        CopilotAction::Start {
            goal,
            surface,
            mode,
            live,
        } => cmd_copilot_start(&goal, surface.as_deref(), mode.as_deref(), live, config),
        CopilotAction::Status { json } => cmd_copilot_status(json),
        CopilotAction::Pause => cmd_copilot_pause(),
        CopilotAction::Resume => cmd_copilot_resume(),
        CopilotAction::Stop => cmd_copilot_stop(),
        CopilotAction::Feedback { nudge_id, rating } => cmd_copilot_feedback(&nudge_id, &rating),
        CopilotAction::Eval {
            fixtures,
            model,
            accelerated,
            json,
        } => cmd_copilot_eval(fixtures.as_deref(), model.as_deref(), accelerated, json),
        CopilotAction::Setup { model, retune } => {
            cmd_copilot_setup(config, model.as_deref(), retune)
        }
    }
}

fn cmd_copilot_eval(
    fixtures: Option<&Path>,
    model: Option<&str>,
    accelerated: bool,
    json: bool,
) -> Result<()> {
    use minutes_core::copilot::eval::{
        builtin_fixtures, load_fixtures_dir, render_report_table, run_suite, EvalOptions,
        ReplayMode,
    };

    let fixtures = match fixtures {
        Some(path) => load_fixtures_dir(path)?,
        None => builtin_fixtures()?,
    };
    if let Some(model) = model.map(str::trim).filter(|model| !model.is_empty()) {
        let report = run_ollama_model_eval(&fixtures, model, accelerated)?;
        if json {
            println!("{}", serde_json::to_string_pretty(&report)?);
        } else {
            print_ollama_model_eval(&report);
        }
        return Ok(());
    }
    let report = run_suite(
        &fixtures,
        EvalOptions {
            mode: if accelerated {
                ReplayMode::Accelerated
            } else {
                ReplayMode::RealTime
            },
        },
    )?;
    if json {
        println!("{}", serde_json::to_string_pretty(&report)?);
    } else {
        print!("{}", render_report_table(&report));
        println!(
            "summary_json={}",
            serde_json::to_string(&serde_json::json!({
                "suite_version": report.suite_version,
                "fixed_seed": report.fixed_seed,
                "mode": report.mode,
                "summary": report.summary,
            }))?
        );
    }
    if !report.summary.baseline_passed {
        anyhow::bail!("copilot eval baseline failed");
    }
    Ok(())
}

#[derive(Debug, Serialize)]
struct OllamaModelEvalRate {
    numerator: usize,
    denominator: usize,
    rate: f64,
}

#[derive(Debug, Serialize)]
struct OllamaModelEvalLatency {
    samples: usize,
    p50_ms: Option<u64>,
    p95_ms: Option<u64>,
}

#[derive(Debug, Serialize)]
struct OllamaModelEvalQuality {
    useful_nudge_precision: OllamaModelEvalRate,
    opportunity_recall: OllamaModelEvalRate,
    no_nudge_quality: OllamaModelEvalRate,
}

#[derive(Debug, Serialize)]
struct OllamaModelEvalSample {
    fixture_id: String,
    evidence_utterance_sequence: u64,
    evidence_time_ms: u64,
    ttft_ms: Option<u64>,
    total_ms: u64,
    schema_valid: bool,
    visible_after_policy: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    matched_opportunity: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    draft: Option<minutes_core::copilot::NudgeDraft>,
    #[serde(skip_serializing_if = "Option::is_none")]
    error: Option<String>,
}

#[derive(Debug, Serialize)]
struct OllamaModelEvalReport {
    suite_version: u32,
    mode: &'static str,
    provider: &'static str,
    model: String,
    fixtures: usize,
    requests: usize,
    schema_valid: OllamaModelEvalRate,
    visible_nudges: usize,
    quality: OllamaModelEvalQuality,
    ttft: OllamaModelEvalLatency,
    total: OllamaModelEvalLatency,
    samples: Vec<OllamaModelEvalSample>,
}

fn run_ollama_model_eval(
    fixtures: &[minutes_core::copilot::eval::EvalFixture],
    model_name: &str,
    accelerated: bool,
) -> Result<OllamaModelEvalReport> {
    use minutes_core::copilot::eval::EVAL_SUITE_VERSION;
    use minutes_core::copilot::{
        BattleCard, CancelToken, CopilotModel, CopilotRequest, CopilotUtterance, ModelStreamEvent,
        NudgePolicy, OllamaCopilotModel, StrategyState, StrategyStateDraft, TranscriptUpdateKind,
    };
    use std::collections::BTreeSet;
    use std::sync::{Arc, Mutex};

    let model = OllamaCopilotModel::new(
        copilot_ollama_base_url(),
        model_name,
        Duration::from_secs(600),
    );
    model
        .prewarm()
        .map_err(|error| anyhow::anyhow!("could not warm Ollama model {model_name}: {error}"))?;

    let mut samples = Vec::new();
    let mut schema_valid = 0usize;
    let mut visible_nudges = 0usize;
    let mut useful_nudges = 0usize;
    let mut matched_opportunities = BTreeSet::new();
    let mut visible_evidence = Vec::<(String, u64)>::new();
    let mut ttft_samples = Vec::new();
    let mut total_samples = Vec::new();

    for (fixture_index, fixture) in fixtures.iter().enumerate() {
        let mut policy = NudgePolicy::for_mode(12_000, fixture.mode);
        let mut previous_evidence_ms = 0u64;
        for (utterance_index, evidence) in fixture.transcript.iter().enumerate() {
            let evidence_time_ms = evidence.offset_ms.saturating_add(evidence.duration_ms);
            if !accelerated && previous_evidence_ms > 0 {
                std::thread::sleep(Duration::from_millis(
                    evidence_time_ms.saturating_sub(previous_evidence_ms),
                ));
            }
            previous_evidence_ms = evidence_time_ms;

            let evidence_revision = (utterance_index + 1) as u64;
            let utterances = fixture.transcript[..=utterance_index]
                .iter()
                .map(|utterance| CopilotUtterance {
                    utterance_sequence: utterance.utterance_sequence,
                    revision: utterance.utterance_sequence,
                    update_kind: TranscriptUpdateKind::Final,
                    source: utterance.source.clone(),
                    text: utterance.final_text.clone(),
                    speaker: None,
                    speaker_verified: false,
                    offset_ms: utterance.offset_ms,
                    duration_ms: utterance.duration_ms,
                })
                .collect();
            let strategy_state = fixture
                .labels
                .strategy
                .as_ref()
                .map(|expected| {
                    StrategyState::from_draft(
                        StrategyStateDraft {
                            open_threads: expected.open_threads.clone(),
                            unmet_goal_items: expected.unmet_goal_items.clone(),
                            unresolved_objections: expected.unresolved_objections.clone(),
                            steer_toward: expected.steer_toward.clone(),
                        },
                        evidence_revision,
                    )
                })
                .unwrap_or_else(StrategyState::empty);
            let request = CopilotRequest {
                goal: fixture.goal.clone(),
                mode: fixture.mode,
                session_epoch: (fixture_index + 1) as u64,
                evidence_revision,
                evidence_utterance_sequence: evidence.utterance_sequence,
                evidence_utterance_revision: evidence.utterance_sequence,
                update_kind: TranscriptUpdateKind::Final,
                utterances,
                battle_card: BattleCard::empty(),
                strategy_state,
            };

            let first_token = Arc::new(Mutex::new(None::<std::time::Instant>));
            let first_token_sink = Arc::clone(&first_token);
            let started = std::time::Instant::now();
            let sink = move |event: ModelStreamEvent| {
                if matches!(event, ModelStreamEvent::TextDelta(ref text) if !text.is_empty()) {
                    first_token_sink
                        .lock()
                        .unwrap()
                        .get_or_insert_with(std::time::Instant::now);
                }
            };
            let result = model.stream_structured(&request, &CancelToken::new(), &sink);
            let completed = std::time::Instant::now();
            let total_ms = duration_ms(completed.duration_since(started));
            let ttft_ms = first_token
                .lock()
                .unwrap()
                .map(|observed| duration_ms(observed.duration_since(started)));
            total_samples.push(total_ms);
            if let Some(ttft_ms) = ttft_ms {
                ttft_samples.push(ttft_ms);
            }

            let mut sample = OllamaModelEvalSample {
                fixture_id: fixture.id.clone(),
                evidence_utterance_sequence: evidence.utterance_sequence,
                evidence_time_ms,
                ttft_ms,
                total_ms,
                schema_valid: false,
                visible_after_policy: false,
                matched_opportunity: None,
                draft: None,
                error: None,
            };
            match result {
                Ok(draft) => {
                    schema_valid = schema_valid.saturating_add(1);
                    sample.schema_valid = true;
                    sample.draft = Some(draft.clone());
                    let now = chrono::Utc
                        .with_ymd_and_hms(2026, 1, 1, 0, 0, 0)
                        .single()
                        .expect("fixed eval date is valid")
                        + chrono::Duration::milliseconds(
                            evidence_time_ms.min(i64::MAX as u64) as i64
                        );
                    if policy.accept(draft.clone(), &request, now).is_some() {
                        sample.visible_after_policy = true;
                        visible_nudges = visible_nudges.saturating_add(1);
                        visible_evidence.push((fixture.id.clone(), evidence_time_ms));
                        if let Some(label_id) = match_model_eval_opportunity(
                            &fixture.labels.opportunities,
                            evidence_time_ms,
                            &draft,
                        ) {
                            useful_nudges = useful_nudges.saturating_add(1);
                            let qualified = format!("{}:{label_id}", fixture.id);
                            matched_opportunities.insert(qualified);
                            sample.matched_opportunity = Some(label_id.to_string());
                        }
                    }
                }
                Err(error) => sample.error = Some(error.to_string()),
            }
            samples.push(sample);
        }
    }

    let opportunity_count = fixtures
        .iter()
        .map(|fixture| fixture.labels.opportunities.len())
        .sum();
    let no_opportunity_count = fixtures
        .iter()
        .map(|fixture| fixture.labels.no_opportunity_ranges.len())
        .sum();
    let clean_no_opportunity_ranges = fixtures
        .iter()
        .flat_map(|fixture| {
            fixture.labels.no_opportunity_ranges.iter().map(|range| {
                !visible_evidence.iter().any(|(fixture_id, evidence_ms)| {
                    fixture_id == &fixture.id
                        && *evidence_ms >= range.start_ms
                        && *evidence_ms <= range.end_ms
                })
            })
        })
        .filter(|clean| *clean)
        .count();
    let requests = samples.len();

    Ok(OllamaModelEvalReport {
        suite_version: EVAL_SUITE_VERSION,
        mode: if accelerated {
            "accelerated"
        } else {
            "real_time"
        },
        provider: "ollama",
        model: model_name.into(),
        fixtures: fixtures.len(),
        requests,
        schema_valid: model_eval_rate(schema_valid, requests),
        visible_nudges,
        quality: OllamaModelEvalQuality {
            useful_nudge_precision: model_eval_rate(useful_nudges, visible_nudges),
            opportunity_recall: model_eval_rate(matched_opportunities.len(), opportunity_count),
            no_nudge_quality: model_eval_rate(clean_no_opportunity_ranges, no_opportunity_count),
        },
        ttft: model_eval_latency(&ttft_samples),
        total: model_eval_latency(&total_samples),
        samples,
    })
}

fn match_model_eval_opportunity<'a>(
    labels: &'a [minutes_core::copilot::eval::OpportunityLabel],
    evidence_time_ms: u64,
    draft: &minutes_core::copilot::NudgeDraft,
) -> Option<&'a str> {
    let text = draft.text.to_ascii_lowercase();
    labels
        .iter()
        .find(|label| {
            evidence_time_ms >= label.start_ms
                && evidence_time_ms <= label.end_ms
                && label.kind.is_none_or(|kind| kind == draft.kind)
                && label
                    .match_any
                    .iter()
                    .any(|needle| text.contains(&needle.to_ascii_lowercase()))
        })
        .map(|label| label.id.as_str())
}

fn model_eval_rate(numerator: usize, denominator: usize) -> OllamaModelEvalRate {
    OllamaModelEvalRate {
        numerator,
        denominator,
        rate: if denominator == 0 {
            1.0
        } else {
            numerator as f64 / denominator as f64
        },
    }
}

fn model_eval_latency(samples: &[u64]) -> OllamaModelEvalLatency {
    OllamaModelEvalLatency {
        samples: samples.len(),
        p50_ms: model_eval_percentile(samples, 0.50),
        p95_ms: model_eval_percentile(samples, 0.95),
    }
}

fn model_eval_percentile(samples: &[u64], percentile: f64) -> Option<u64> {
    if samples.is_empty() {
        return None;
    }
    let mut sorted = samples.to_vec();
    sorted.sort_unstable();
    let rank = (percentile.clamp(0.0, 1.0) * sorted.len() as f64).ceil() as usize;
    sorted.get(rank.saturating_sub(1)).copied()
}

fn print_ollama_model_eval(report: &OllamaModelEvalReport) {
    println!("Coach model eval | ollama/{}", report.model);
    println!(
        "schema valid: {}/{} ({:.1}%)",
        report.schema_valid.numerator,
        report.schema_valid.denominator,
        report.schema_valid.rate * 100.0
    );
    println!(
        "visible nudges: {} | useful precision: {:.1}% | opportunity recall: {:.1}% | no-nudge quality: {:.1}%",
        report.visible_nudges,
        report.quality.useful_nudge_precision.rate * 100.0,
        report.quality.opportunity_recall.rate * 100.0,
        report.quality.no_nudge_quality.rate * 100.0,
    );
    println!(
        "TTFT p50/p95: {:?}/{:?} ms | total p50/p95: {:?}/{:?} ms",
        report.ttft.p50_ms, report.ttft.p95_ms, report.total.p50_ms, report.total.p95_ms,
    );
}

struct LiveCaptureGuard {
    stop: std::sync::Arc<std::sync::atomic::AtomicBool>,
    thread: Option<std::thread::JoinHandle<()>>,
}

impl LiveCaptureGuard {
    fn new(
        stop: std::sync::Arc<std::sync::atomic::AtomicBool>,
        thread: Option<std::thread::JoinHandle<()>>,
    ) -> Self {
        Self { stop, thread }
    }

    fn stop_and_join(&mut self) -> std::thread::Result<()> {
        self.stop.store(true, std::sync::atomic::Ordering::Release);
        self.thread.take().map_or(Ok(()), |thread| thread.join())
    }
}

impl Drop for LiveCaptureGuard {
    fn drop(&mut self) {
        let _ = self.stop_and_join();
    }
}

#[cfg(feature = "whisper")]
fn recording_has_live_text_disabled() -> bool {
    minutes_core::live_transcript::session_status()
        .disabled
        .is_some()
}

#[cfg(not(feature = "whisper"))]
fn recording_has_live_text_disabled() -> bool {
    false
}

fn cmd_copilot_start(
    goal: &str,
    surface: Option<&str>,
    mode: Option<&str>,
    own_live_capture: bool,
    config: &Config,
) -> Result<()> {
    use minutes_core::copilot::{
        BattleCard, CaptureAttachPlan, CaptureRelayClient, CopilotEvidenceMode, CopilotRequest,
        CopilotRunner, CopilotSessionStatus, CopilotState, CopilotUtterance, DepthLaneConfig,
        MeetingMode, NudgePolicy, OllamaCopilotModel, PartialLatencySeed, RelayCursor, RelayFrame,
        RelayTranscriptUpdate, RepositoryGrounding, RunnerEvent, StrategyState,
        TranscriptUpdateKind,
    };
    use minutes_core::live_partials::{self, LivePartialEvent, DEFAULT_PARTIAL_CHANNEL_CAPACITY};
    use std::collections::VecDeque;
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::sync::Arc;
    use std::time::Instant;

    let goal = goal.trim();
    if goal.is_empty() {
        anyhow::bail!("Tell Coach what you want help with using --goal \"...\"");
    }
    let surface = surface.unwrap_or(config.copilot.surface.as_str());
    if !matches!(surface, "tui" | "stdout") {
        anyhow::bail!(
            "Coach does not recognize that display choice. Use tui or stdout in config.toml"
        );
    }
    let mode = mode
        .unwrap_or(config.copilot.mode.as_str())
        .parse::<MeetingMode>()
        .map_err(anyhow::Error::msg)?;

    let candidates: Vec<Arc<dyn minutes_core::copilot::CopilotModel>> = vec![
        Arc::new(OllamaCopilotModel::from_config(&config.copilot)),
        Arc::new(minutes_core::copilot::AppleFoundationCopilotModel::new(
            "apple-foundation-model",
        )),
        Arc::new(minutes_core::copilot::CloudCopilotModel::new(
            config.copilot.fast_model.clone(),
        )),
    ];
    let requested_provider = match config.copilot.resolved_fast_provider() {
        "auto-local" => None,
        provider => Some(provider),
    };
    let (model, provider_selection) = match minutes_core::copilot::route_fast_model(
        candidates,
        requested_provider,
        minutes_core::copilot::RoutingPolicy::local_first(
            config.copilot.allow_cloud,
            4_096,
            config.copilot.target_latency_ms,
        ),
    ) {
        minutes_core::copilot::FastModelRoute::Selected { model, detail, .. } => (model, detail),
        minutes_core::copilot::FastModelRoute::SetupRequired { message, probes } => {
            let setup = minutes_core::copilot::CopilotSetupNeeded::private_ai();
            let status = CopilotSessionStatus {
                goal: goal.into(),
                surface: surface.into(),
                capture_attachment: "Coach did not open a recording while setup is needed.".into(),
                provider_selection: message.clone(),
                setup_needed: Some(setup.clone()),
                input_mode: minutes_core::copilot::CopilotInputMode::FinalOnly,
                updated_ts: chrono::Utc::now(),
                ..CopilotSessionStatus::default()
            };
            minutes_core::copilot::write_session_status(&status)?;
            for probe in probes {
                tracing::debug!(
                    provider = %probe.provider,
                    model = %probe.model,
                    detail = %probe.detail,
                    measured_latency_ms = probe.measured_latency_ms,
                    context_window_tokens = probe.context_window_tokens,
                    "Coach model probe requires setup"
                );
            }
            eprintln!("{}", format_copilot_setup_needed(&setup));
            return Ok(());
        }
    };

    let session_guard = minutes_core::copilot::create_session_guard().map_err(|error| {
        tracing::debug!(%error, "Coach session lock failed");
        anyhow::anyhow!("Coach is already running. Stop it before starting another session")
    })?;
    minutes_core::copilot::clear_session_controls()?;

    let external_capture = copilot_external_capture_active();
    let in_process_live = own_live_capture && !external_capture;
    #[cfg(not(feature = "whisper"))]
    if in_process_live {
        anyhow::bail!(
            "in-process copilot live capture requires the whisper feature; external attachment remains final_only"
        );
    }
    let mut relay_client = if external_capture {
        match connect_capture_relay_with_retry(RelayCursor::default(), Duration::from_secs(2)) {
            Ok(client) => Some(client),
            Err(error) => {
                let plan =
                    minutes_core::copilot::plan_capture_attachment(true, false, own_live_capture);
                let CaptureAttachPlan::RefuseDuplicate { message } = plan else {
                    unreachable!("an active capture without a relay must be refused")
                };
                anyhow::bail!("{message} Attachment detail: {error}");
            }
        }
    } else {
        None
    };
    // A recording with the sidecar off publishes nothing; refuse rather than
    // listen to silence until it stops.
    if relay_client.is_some() && recording_has_live_text_disabled() {
        anyhow::bail!("{}", minutes_core::copilot::RECORDING_WITHOUT_LIVE_TEXT);
    }
    let evidence_mode = relay_client
        .as_ref()
        .map(|client| client.discovery().evidence_mode)
        .unwrap_or_else(|| copilot_evidence_mode(own_live_capture, external_capture, config));
    let capture_attachment = if in_process_live {
        if evidence_mode == CopilotEvidenceMode::InProcessPartials {
            "Coach is listening in real time. Its live capture will be finalized when Coach stops."
                .into()
        } else {
            "Coach is listening to completed sentences from its live capture.".into()
        }
    } else if let Some(client) = relay_client.as_ref() {
        let _ = client;
        "Coach is listening to the current recording. Your recording remains in control of the microphone."
            .into()
    } else {
        copilot_capture_attachment()
    };
    eprintln!("Coach is getting ready...");
    tracing::debug!(%provider_selection, "Coach selected its fast model");
    eprintln!("{capture_attachment}");
    if evidence_mode == CopilotEvidenceMode::FinalOnly {
        eprintln!(
            "{}",
            minutes_core::copilot::CopilotInputMode::FinalOnly
                .user_message()
                .expect("final-only input has user guidance")
        );
    }
    if own_live_capture && external_capture {
        eprintln!("Coach attached to the active recording without opening another microphone.");
    }
    if !config.copilot.enabled {
        eprintln!("Coach is on for this meeting only.");
    }

    // Retrieval belongs exclusively to the slow worker. The first stable final
    // triggers an asynchronous refresh; fast requests start with an empty card.
    let battle_card = BattleCard::empty();
    let grounding = config.copilot.history_grounding.then(|| {
        Arc::new(RepositoryGrounding::new(config.clone()))
            as Arc<dyn minutes_core::copilot::GroundingSource>
    });

    let runner = CopilotRunner::start_with_depth(
        model,
        NudgePolicy::for_mode(config.copilot.nudge_ttl_ms, mode),
        Duration::from_millis(config.copilot.partial_debounce_ms),
        grounding,
        DepthLaneConfig::new(
            Duration::from_secs(config.copilot.depth_refresh_secs),
            Duration::from_secs(config.copilot.grounding_refresh_secs),
        ),
    );
    let session_epoch = runner.session_epoch();
    let stop = Arc::new(AtomicBool::new(false));
    let stop_for_signal = stop.clone();
    ctrlc::set_handler(move || {
        stop_for_signal.store(true, Ordering::Release);
    })?;

    let (partial_publisher, mut partial_subscriber) =
        if evidence_mode == CopilotEvidenceMode::InProcessPartials {
            let (publisher, subscriber) =
                live_partials::channel(session_epoch, DEFAULT_PARTIAL_CHANNEL_CAPACITY);
            (Some(publisher), Some(subscriber))
        } else {
            (None, None)
        };

    #[cfg(feature = "whisper")]
    let (capture_result_rx, capture_thread) = if in_process_live {
        let (result_tx, result_rx) = std::sync::mpsc::channel();
        let capture_stop = Arc::clone(&stop);
        let capture_config = config.clone();
        let thread = std::thread::Builder::new()
            .name("copilot-live-capture".into())
            .spawn(move || {
                let result = minutes_core::live_transcript::run_with_partials(
                    capture_stop,
                    &capture_config,
                    None,
                    partial_publisher,
                );
                let _ = result_tx.send(result);
            })?;
        (Some(result_rx), Some(thread))
    } else {
        (None, None)
    };
    #[cfg(not(feature = "whisper"))]
    type LiveCaptureResult = Result<(usize, f64, PathBuf), minutes_core::MinutesError>;
    #[cfg(not(feature = "whisper"))]
    let capture_result_rx: Option<std::sync::mpsc::Receiver<LiveCaptureResult>> = None;
    #[cfg(not(feature = "whisper"))]
    let capture_thread: Option<std::thread::JoinHandle<()>> = None;
    #[cfg(not(feature = "whisper"))]
    drop(partial_publisher);
    // From this point onward every return and unwind stops and joins capture,
    // allowing live_transcript::run_with_partials to finalize its WAV.
    let mut capture_guard = LiveCaptureGuard::new(Arc::clone(&stop), capture_thread);

    let mut cursor = minutes_core::events::latest_event_seq();
    let mut next_evidence_revision = cursor;
    let mut latest_partial_identity_seen = None;
    let mut utterances: VecDeque<CopilotUtterance> = VecDeque::new();
    let mut paused = false;
    let mut last_status_write = std::time::Instant::now() - Duration::from_secs(2);
    let mut status = CopilotSessionStatus {
        active: true,
        pid: Some(std::process::id()),
        goal: goal.into(),
        surface: surface.into(),
        cursor,
        relay_cursor: relay_client.as_ref().map(CaptureRelayClient::cursor),
        evidence_mode,
        capture_attachment: capture_attachment.clone(),
        provider_selection,
        setup_needed: None,
        input_mode: if evidence_mode == CopilotEvidenceMode::FinalOnly {
            minutes_core::copilot::CopilotInputMode::FinalOnly
        } else {
            minutes_core::copilot::CopilotInputMode::Realtime
        },
        health: runner.health(),
        updated_ts: chrono::Utc::now(),
    };
    minutes_core::copilot::write_session_status(&status)?;

    eprintln!(
        "Coach is listening in {mode} mode. Press Ctrl-C or run `minutes coach stop` to stop."
    );
    let mut capture_failure = None;
    let mut relay_reconnect_cursor = relay_client
        .as_ref()
        .map(CaptureRelayClient::cursor)
        .unwrap_or_default();
    let mut relay_reconnect_after = Instant::now();
    let mut relay_shutdown = false;

    while !stop.load(Ordering::Acquire) {
        if minutes_core::copilot::copilot_stop_path().exists() {
            break;
        }

        match minutes_core::copilot::take_feedback_request() {
            Ok(Some(feedback)) => {
                let outcome = runner.record_feedback(feedback.nudge_id, feedback.feedback);
                if outcome == minutes_core::copilot::FeedbackOutcome::DroppedQueueFull {
                    tracing::warn!("copilot feedback queue full; feedback was not applied");
                }
            }
            Ok(None) => {}
            Err(error) => tracing::warn!(error = %error, "failed to read copilot feedback"),
        }

        let pause_requested = minutes_core::copilot::copilot_pause_path().exists();
        if pause_requested != paused {
            paused = pause_requested;
            if paused {
                runner.pause();
                eprintln!("Coach is paused. Your recording continues.");
            } else {
                runner.resume();
                eprintln!("Coach is listening again.");
            }
        }

        if let Some(result_rx) = capture_result_rx.as_ref() {
            match result_rx.try_recv() {
                Ok(Ok((lines, duration, path))) => {
                    eprintln!(
                        "In-process live capture ended: {lines} utterances in {duration:.0}s ({})",
                        path.display()
                    );
                    break;
                }
                Ok(Err(error)) => {
                    capture_failure = Some(anyhow::anyhow!(error));
                    break;
                }
                Err(std::sync::mpsc::TryRecvError::Empty) => {}
                Err(std::sync::mpsc::TryRecvError::Disconnected) => {
                    capture_failure = Some(anyhow::anyhow!(
                        "in-process live capture worker exited without a result"
                    ));
                    break;
                }
            }
        }

        if relay_client.is_none()
            && external_capture
            && !relay_shutdown
            && Instant::now() >= relay_reconnect_after
        {
            match CaptureRelayClient::connect(relay_reconnect_cursor.clone()) {
                Ok(client) => {
                    eprintln!(
                        "Reattached to capture owner PID {} at transcript cursor {} / nudge cursor {}.",
                        client.discovery().owner_pid,
                        relay_reconnect_cursor.transcript_seq,
                        relay_reconnect_cursor.nudge_seq
                    );
                    relay_client = Some(client);
                }
                Err(error) => {
                    tracing::warn!(error = %error, "capture relay reconnect failed");
                    relay_reconnect_after = Instant::now() + Duration::from_secs(1);
                }
            }
        }

        if let Some(client) = relay_client.as_mut() {
            let mut relay_error = None;
            loop {
                match client.try_recv() {
                    Ok(Some(RelayFrame::Transcript { update, .. })) => match update {
                        RelayTranscriptUpdate::Superseded {
                            through_utterance_sequence,
                            ..
                        } => {
                            runner.retract_partials(session_epoch, through_utterance_sequence);
                            utterances.retain(|utterance| {
                                utterance.update_kind == TranscriptUpdateKind::Final
                                    || utterance.utterance_sequence > through_utterance_sequence
                            });
                        }
                        RelayTranscriptUpdate::Utterance {
                            mut utterance,
                            producer_latency_ms,
                            ..
                        } if utterance.update_kind == TranscriptUpdateKind::Partial => {
                            let Some(text) = normalize_copilot_partial_text(&utterance.text) else {
                                continue;
                            };
                            utterance.text = text;
                            utterance.source = "capture-relay".into();
                            let identity = (utterance.utterance_sequence, utterance.revision);
                            if latest_partial_identity_seen != Some(identity) {
                                runner.supersede_partial_revision(
                                    session_epoch,
                                    identity.0,
                                    identity.1,
                                );
                                latest_partial_identity_seen = Some(identity);
                            }
                            utterances.retain(|existing| {
                                existing.update_kind == TranscriptUpdateKind::Final
                                    || existing.utterance_sequence != utterance.utterance_sequence
                            });
                            utterances.push_back(utterance.clone());
                            trim_copilot_utterances(&mut utterances);

                            next_evidence_revision = next_evidence_revision.saturating_add(1);
                            let now = Instant::now();
                            let audio_received_at = now
                                .checked_sub(Duration::from_millis(producer_latency_ms))
                                .unwrap_or(now);
                            let request = CopilotRequest {
                                goal: goal.into(),
                                mode,
                                session_epoch,
                                evidence_revision: next_evidence_revision,
                                evidence_utterance_sequence: utterance.utterance_sequence,
                                evidence_utterance_revision: utterance.revision,
                                update_kind: TranscriptUpdateKind::Partial,
                                utterances: utterances.iter().cloned().collect(),
                                battle_card: battle_card.clone(),
                                strategy_state: StrategyState::empty(),
                            };
                            let _ = runner.submit_with_latency(
                                request,
                                PartialLatencySeed {
                                    session_epoch,
                                    utterance_sequence: utterance.utterance_sequence,
                                    utterance_revision: utterance.revision,
                                    audio_received_at,
                                    partial_published_at: now,
                                    trigger_at: now,
                                    context_ready_at: Instant::now(),
                                },
                            );
                        }
                        RelayTranscriptUpdate::Utterance { .. } => {
                            // Finals remain sourced from the existing durable
                            // event cursor below. The relay mirror is only the
                            // low-latency transport and reconnect cursor.
                        }
                    },
                    Ok(Some(RelayFrame::Shutdown { reason })) => {
                        eprintln!("Capture owner stopped: {reason}. Copilot is stopping too.");
                        relay_shutdown = true;
                        stop.store(true, Ordering::Release);
                        break;
                    }
                    Ok(Some(RelayFrame::Gap {
                        stream,
                        requested_after,
                        available_from,
                    })) => {
                        eprintln!(
                            "Copilot reattached after missing some {stream} updates (cursor {requested_after}; replay starts at {available_from})."
                        );
                    }
                    Ok(Some(_)) => {}
                    Ok(None) => break,
                    Err(error) => {
                        relay_error = Some(error);
                        break;
                    }
                }
            }
            relay_reconnect_cursor = client.cursor();
            if let Some(error) = relay_error {
                eprintln!(
                    "Capture attachment was interrupted ({error}). Reconnecting without opening another microphone..."
                );
                relay_client = None;
                relay_reconnect_after = Instant::now() + Duration::from_millis(250);
            }
        }

        if let Some(subscriber) = partial_subscriber.as_mut() {
            if let Some(identity) = subscriber.latest_identity() {
                if latest_partial_identity_seen != Some(identity) {
                    runner.supersede_partial_revision(session_epoch, identity.0, identity.1);
                    latest_partial_identity_seen = Some(identity);
                }
            }

            while let Some(partial_event) = subscriber.try_recv() {
                match partial_event {
                    LivePartialEvent::Superseded(signal) => {
                        runner.retract_partials(
                            signal.session_epoch,
                            signal.through_utterance_sequence,
                        );
                        utterances.retain(|utterance| {
                            utterance.update_kind == TranscriptUpdateKind::Final
                                || utterance.utterance_sequence > signal.through_utterance_sequence
                        });
                    }
                    LivePartialEvent::Partial(partial) => {
                        if !subscriber.is_current(&partial) {
                            continue;
                        }
                        let Some(text) = normalize_copilot_partial_text(&partial.text) else {
                            continue;
                        };
                        let trigger_at = Instant::now();
                        utterances.retain(|utterance| {
                            utterance.update_kind == TranscriptUpdateKind::Final
                                || utterance.utterance_sequence != partial.utterance_sequence
                        });
                        let duration_ms = partial
                            .partial_published_at
                            .saturating_duration_since(partial.audio_received_at)
                            .as_millis()
                            .min(u64::MAX as u128) as u64;
                        utterances.push_back(CopilotUtterance {
                            utterance_sequence: partial.utterance_sequence,
                            revision: partial.revision,
                            update_kind: TranscriptUpdateKind::Partial,
                            source: "in-process-live".into(),
                            text,
                            speaker: partial.speaker,
                            speaker_verified: false,
                            offset_ms: partial.offset_ms,
                            duration_ms,
                        });
                        while utterances.len() > 24
                            || utterances.iter().map(|item| item.text.len()).sum::<usize>() > 6_000
                        {
                            utterances.pop_front();
                        }

                        next_evidence_revision = next_evidence_revision.saturating_add(1);
                        let request = CopilotRequest {
                            goal: goal.into(),
                            mode,
                            session_epoch,
                            evidence_revision: next_evidence_revision,
                            evidence_utterance_sequence: partial.utterance_sequence,
                            evidence_utterance_revision: partial.revision,
                            update_kind: TranscriptUpdateKind::Partial,
                            utterances: utterances.iter().cloned().collect(),
                            battle_card: battle_card.clone(),
                            strategy_state: StrategyState::empty(),
                        };
                        let context_ready_at = Instant::now();
                        let _ = runner.submit_with_latency(
                            request,
                            PartialLatencySeed {
                                session_epoch,
                                utterance_sequence: partial.utterance_sequence,
                                utterance_revision: partial.revision,
                                audio_received_at: partial.audio_received_at,
                                partial_published_at: partial.partial_published_at,
                                trigger_at,
                                context_ready_at,
                            },
                        );
                    }
                }
            }
        }

        for envelope in minutes_core::events::read_events_since_seq(cursor, None) {
            cursor = cursor.max(envelope.seq);
            let minutes_core::events::MinutesEvent::LiveUtteranceFinal {
                source,
                text,
                speaker,
                offset_ms,
                duration_ms,
                ..
            } = envelope.event
            else {
                continue;
            };
            if text.trim().is_empty() {
                continue;
            }

            if let Some(finalized_partial_through) = utterances
                .iter()
                .filter(|utterance| utterance.update_kind == TranscriptUpdateKind::Partial)
                .map(|utterance| utterance.utterance_sequence)
                .max()
            {
                // The final is authoritative for the current in-process
                // utterance. Invalidate model work before building its prompt,
                // and never carry the provisional text into a final request.
                runner.retract_partials(session_epoch, finalized_partial_through);
                utterances.retain(|utterance| {
                    utterance.update_kind == TranscriptUpdateKind::Final
                        || utterance.utterance_sequence > finalized_partial_through
                });
            }

            utterances.push_back(CopilotUtterance {
                utterance_sequence: envelope.seq,
                revision: envelope.seq,
                update_kind: TranscriptUpdateKind::Final,
                source,
                text,
                // `live.utterance.final` does not carry independent identity
                // verification. Preserve the raw value for future evidence,
                // but force the model-facing label to "the other speaker".
                speaker,
                speaker_verified: false,
                offset_ms,
                duration_ms,
            });
            while utterances.len() > 24
                || utterances.iter().map(|item| item.text.len()).sum::<usize>() > 6_000
            {
                utterances.pop_front();
            }

            next_evidence_revision = next_evidence_revision.saturating_add(1).max(envelope.seq);
            let request = CopilotRequest {
                goal: goal.into(),
                mode,
                session_epoch,
                evidence_revision: next_evidence_revision,
                evidence_utterance_sequence: envelope.seq,
                evidence_utterance_revision: 1,
                update_kind: TranscriptUpdateKind::Final,
                utterances: utterances.iter().cloned().collect(),
                battle_card: battle_card.clone(),
                strategy_state: StrategyState::empty(),
            };
            let _ = runner.submit(request);
        }

        while let Some(event) = runner.try_recv() {
            match event {
                RunnerEvent::Nudge(nudge) => {
                    // Close the poll-to-render gap against the producer itself,
                    // not only the runner's last mutex state.
                    if !copilot_nudge_is_fresh_for_render(&nudge, partial_subscriber.as_ref()) {
                        continue;
                    }
                    render_copilot_nudge(&nudge, surface)?;
                    if external_capture || in_process_live {
                        if let Err(error) = CaptureRelayClient::publish_nudge(nudge.clone()) {
                            tracing::warn!(error = %error, "failed to publish nudge to capture relay");
                        }
                    }
                }
                RunnerEvent::Degraded { error } => {
                    tracing::debug!(%error, "Coach suggestion failed");
                    eprintln!("{}.", CopilotState::Degraded.user_message());
                }
                RunnerEvent::DepthDegraded { error } => {
                    eprintln!(
                        "Copilot depth lane degraded: {error}. Fast coaching and capture continue unaffected."
                    );
                }
                RunnerEvent::RequestCancelled { .. }
                | RunnerEvent::EvidenceRetracted { .. }
                | RunnerEvent::StateChanged(_)
                | RunnerEvent::Model(_)
                | RunnerEvent::TopicShiftDetected { .. }
                | RunnerEvent::GroundingRefreshed { .. }
                | RunnerEvent::StrategyUpdated { .. }
                | RunnerEvent::PolicyAdjusted(_) => {}
            }
        }

        runner.tick(chrono::Utc::now());
        if last_status_write.elapsed() >= Duration::from_secs(1) {
            status.cursor = cursor;
            status.relay_cursor = relay_client.as_ref().map(CaptureRelayClient::cursor);
            status.health = runner.health();
            status.updated_ts = chrono::Utc::now();
            status.capture_attachment = if in_process_live || external_capture {
                capture_attachment.clone()
            } else {
                copilot_capture_attachment()
            };
            if let Err(error) = minutes_core::copilot::write_session_status(&status) {
                tracing::debug!(error = %error, "failed to update copilot status sidecar");
            }
            last_status_write = std::time::Instant::now();
        }

        std::thread::sleep(Duration::from_millis(200));
    }

    if capture_guard.stop_and_join().is_err() && capture_failure.is_none() {
        capture_failure = Some(anyhow::anyhow!("in-process live capture worker panicked"));
    }
    runner.stop();
    status.active = false;
    status.pid = None;
    status.health = runner.health();
    status.health.state = CopilotState::Off;
    status.updated_ts = chrono::Utc::now();
    minutes_core::copilot::write_session_status(&status)?;
    minutes_core::copilot::clear_session_controls()?;
    drop(session_guard);
    if in_process_live {
        eprintln!("Coach stopped. Its live capture was finalized safely.");
    } else {
        eprintln!("Coach stopped. Your recording was not changed.");
    }
    if let Some(error) = capture_failure {
        return Err(error);
    }
    Ok(())
}

fn render_copilot_nudge(nudge: &minutes_core::copilot::Nudge, surface: &str) -> Result<()> {
    let stdout = std::io::stdout();
    let terminal = stdout.is_terminal();
    let mut stdout = stdout.lock();
    render_copilot_nudge_to(nudge, surface, terminal, &mut stdout)
}

fn render_copilot_nudge_to(
    nudge: &minutes_core::copilot::Nudge,
    surface: &str,
    terminal: bool,
    writer: &mut dyn Write,
) -> Result<()> {
    if surface == "stdout" {
        writeln!(writer, "{}", serde_json::to_string(nudge)?)?;
        writer.flush()?;
        return Ok(());
    }

    writeln!(writer, "{}", format_copilot_nudge(nudge, terminal))?;
    writer.flush()?;
    Ok(())
}

fn copilot_nudge_is_fresh_for_render(
    nudge: &minutes_core::copilot::Nudge,
    partial_subscriber: Option<&minutes_core::live_partials::LivePartialSubscriber>,
) -> bool {
    nudge
        .grounded_partial_identity()
        .is_none_or(|(sequence, revision)| {
            partial_subscriber.is_some_and(|subscriber| {
                subscriber.is_identity_current(nudge.session_epoch, sequence, revision)
            })
        })
}

fn normalize_copilot_partial_text(text: &str) -> Option<String> {
    let text = text.trim();
    (!text.is_empty()).then(|| text.to_string())
}

fn trim_copilot_utterances(
    utterances: &mut std::collections::VecDeque<minutes_core::copilot::CopilotUtterance>,
) {
    while utterances.len() > 24
        || utterances.iter().map(|item| item.text.len()).sum::<usize>() > 6_000
    {
        utterances.pop_front();
    }
}

fn connect_capture_relay_with_retry(
    cursor: minutes_core::copilot::RelayCursor,
    timeout: Duration,
) -> Result<minutes_core::copilot::CaptureRelayClient, minutes_core::copilot::CaptureRelayError> {
    let deadline = std::time::Instant::now() + timeout;
    loop {
        match minutes_core::copilot::CaptureRelayClient::connect(cursor.clone()) {
            Ok(client) => return Ok(client),
            Err(error) if std::time::Instant::now() < deadline => {
                tracing::debug!(error = %error, "waiting for capture relay discovery");
                std::thread::sleep(Duration::from_millis(50));
            }
            Err(error) => return Err(error),
        }
    }
}

fn copilot_external_capture_active() -> bool {
    minutes_core::pid::inspect_pid_file(&minutes_core::pid::pid_path()).is_active()
        || minutes_core::pid::inspect_pid_file(&minutes_core::pid::live_transcript_pid_path())
            .is_active()
}

fn copilot_evidence_mode(
    own_live_capture: bool,
    external_capture: bool,
    config: &Config,
) -> minutes_core::copilot::CopilotEvidenceMode {
    if own_live_capture
        && !external_capture
        && config.copilot.live_partials
        && copilot_runtime_has_live_partials(config)
    {
        minutes_core::copilot::CopilotEvidenceMode::InProcessPartials
    } else {
        minutes_core::copilot::CopilotEvidenceMode::FinalOnly
    }
}

#[cfg(feature = "whisper")]
fn copilot_runtime_has_live_partials(config: &Config) -> bool {
    minutes_core::live_transcript::resolved_standalone_backend(config)
        .eq_ignore_ascii_case("whisper")
}

#[cfg(not(feature = "whisper"))]
fn copilot_runtime_has_live_partials(_config: &Config) -> bool {
    false
}

fn copilot_nudge_label(kind: minutes_core::copilot::NudgeKind) -> &'static str {
    use minutes_core::copilot::NudgeKind;

    match kind {
        NudgeKind::Say => "Try saying",
        NudgeKind::Ask => "Ask",
        NudgeKind::Clarify => "Clarify",
        NudgeKind::Hold => "Give it a moment",
        NudgeKind::Watch => "Keep an eye on",
    }
}

fn format_copilot_nudge(nudge: &minutes_core::copilot::Nudge, terminal: bool) -> String {
    let label = copilot_nudge_label(nudge.kind);
    if terminal {
        format!(
            "\n\x1b[1;36m┌ {label}\x1b[0m  \x1b[2m{}\x1b[0m\n\x1b[1m│ {}\x1b[0m\n\x1b[2m└ Based on what was just said\x1b[0m",
            nudge.source_chip, nudge.text
        )
    } else {
        format!("{label}: {} — Based on: {}", nudge.text, nudge.source_chip)
    }
}

fn format_copilot_setup_needed(setup: &minutes_core::copilot::CopilotSetupNeeded) -> String {
    format!(
        "{}\n\n{}:\n  {}\n\nThen start Coach again.",
        setup.message, setup.action.label, setup.action.command
    )
}

const COACH_WAITING_FOR_RECORDING: &str = "Coach is waiting for a recording to start.";

fn copilot_capture_attachment() -> String {
    let recording = minutes_core::pid::inspect_pid_file(&minutes_core::pid::pid_path());
    let live = minutes_core::pid::inspect_pid_file(&minutes_core::pid::live_transcript_pid_path());
    if recording.is_active() {
        return "Coach is listening to the current recording.".into();
    }
    if live.is_active() {
        return "Coach is listening to the live meeting.".into();
    }
    COACH_WAITING_FOR_RECORDING.into()
}

#[derive(Debug, Serialize)]
struct CopilotStatusJson {
    schema_version: u32,
    active: bool,
    state: &'static str,
    pid: Option<u32>,
    surface: Option<&'static str>,
    evidence_cursor: u64,
    input_mode: &'static str,
    setup_needed: bool,
}

fn copilot_status_state(status: &minutes_core::copilot::CopilotSessionStatus) -> &'static str {
    use minutes_core::copilot::CopilotState;

    if !status.active {
        return "Off";
    }
    match status.health.state {
        // A live PID with a not-yet-published health sidecar is still an
        // active engine. Report the closed operational startup state.
        CopilotState::Off => "Arming",
        CopilotState::Arming => "Arming",
        CopilotState::Listening => "Listening",
        CopilotState::Thinking => "Thinking",
        CopilotState::Nudge => "Nudge",
        CopilotState::Paused => "Paused",
        CopilotState::Degraded => "Degraded",
    }
}

fn copilot_status_json(status: &minutes_core::copilot::CopilotSessionStatus) -> CopilotStatusJson {
    let surface = if status.active {
        match status.surface.as_str() {
            "stdout" => Some("stdout"),
            "tui" => Some("tui"),
            _ => None,
        }
    } else {
        None
    };
    let input_mode = match status.input_mode {
        minutes_core::copilot::CopilotInputMode::Realtime => "realtime",
        minutes_core::copilot::CopilotInputMode::FinalOnly => "final_only",
    };

    CopilotStatusJson {
        schema_version: 1,
        active: status.active,
        state: copilot_status_state(status),
        pid: if status.active { status.pid } else { None },
        surface,
        evidence_cursor: status.cursor,
        input_mode,
        setup_needed: status.setup_needed.is_some(),
    }
}

fn cmd_copilot_status(json: bool) -> Result<()> {
    let mut status = minutes_core::copilot::read_session_status();
    if json {
        println!("{}", serde_json::to_string(&copilot_status_json(&status))?);
        return Ok(());
    }
    if status.active {
        status.capture_attachment = copilot_capture_attachment();
    }
    println!("{}", format_copilot_status(&status));
    Ok(())
}

fn format_copilot_status(status: &minutes_core::copilot::CopilotSessionStatus) -> String {
    let mut lines = vec![format!("Coach status: {}.", status.user_summary())];
    if let Some(setup) = &status.setup_needed {
        lines.push(String::new());
        lines.push(format_copilot_setup_needed(setup));
        return lines.join("\n");
    }
    if !status.active {
        return lines.join("\n");
    }
    if !status.goal.trim().is_empty() {
        lines.push(format!("Meeting goal: {}", status.goal));
    }
    if let Some(message) = status.user_model_summary() {
        lines.push(message.into());
    }
    if let Some(message) = status.input_mode.user_message() {
        lines.push(message.into());
    }
    if !status.capture_attachment.trim().is_empty() {
        lines.push(status.capture_attachment.clone());
    }
    lines.join("\n")
}

fn cmd_copilot_pause() -> Result<()> {
    if !minutes_core::copilot::read_session_status().active {
        anyhow::bail!("Coach is not running");
    }
    minutes_core::copilot::request_pause()?;
    eprintln!("Coach will pause. Your recording continues.");
    Ok(())
}

fn cmd_copilot_resume() -> Result<()> {
    if !minutes_core::copilot::read_session_status().active {
        anyhow::bail!("Coach is not running");
    }
    minutes_core::copilot::request_resume()?;
    eprintln!("Coach will start listening again.");
    Ok(())
}

fn request_copilot_stop_before_status(
    request_stop: impl FnOnce() -> std::io::Result<()>,
    read_status: impl FnOnce() -> minutes_core::copilot::CopilotSessionStatus,
) -> Result<bool> {
    request_stop()?;
    Ok(read_status().active)
}

fn cmd_copilot_stop() -> Result<()> {
    // The stop marker is idempotent and must be written before inspecting any
    // session sidecar. Terminal control cannot depend on a successful read.
    let active = request_copilot_stop_before_status(
        minutes_core::copilot::request_stop,
        minutes_core::copilot::read_session_status,
    )?;
    if !active {
        eprintln!("Coach is already off.");
        return Ok(());
    }
    eprintln!("Coach will stop. Your recording continues.");
    Ok(())
}

fn cmd_copilot_setup(config: &mut Config, forced_model: Option<&str>, retune: bool) -> Result<()> {
    use minutes_core::config::{
        decide_copilot_model, CopilotModelDecision, CopilotModelProbeResult,
    };

    let base_url = copilot_ollama_base_url();
    let forced_model = forced_model.map(str::trim);
    if forced_model.is_some_and(str::is_empty) {
        anyhow::bail!("Choose a model tag after `--model`.");
    }

    eprintln!("Checking Coach's private AI on this computer...");
    let initial_probe = probe_ollama_models(&base_url, OLLAMA_PROBE_TIMEOUT);

    // Preserve setup for explicitly selected non-Ollama implementations. The
    // Ollama API probe still happens first so an installed app is never
    // mistaken for missing just because its CLI is not on PATH.
    let requested_provider = match config.copilot.resolved_fast_provider() {
        "auto-local" => None,
        provider => Some(provider),
    };
    if forced_model.is_none()
        && !retune
        && requested_provider.is_some_and(|provider| provider != "ollama")
    {
        return finish_copilot_setup(&config.copilot);
    }

    let mut models = match initial_probe {
        Ok(models) => models,
        Err(error) => {
            tracing::debug!(%error, %base_url, "Coach could not reach the Ollama API");
            let cli_present = command_is_available("ollama");
            let brew_present = command_is_available("brew");
            match decide_copilot_setup(false, false, brew_present, cli_present) {
                CopilotSetupAction::StartOllama => {
                    eprintln!("Starting Coach's private AI...");
                    start_ollama(cli_present, brew_present)?;
                }
                CopilotSetupAction::InstallWithBrew => {
                    eprintln!("Installing the free private AI Coach uses...");
                    run_copilot_setup_step(
                        "brew",
                        &["install", "ollama"],
                        "Coach could not install Ollama. Download the free app at https://ollama.com/download, open it once, then run `minutes coach setup` again",
                    )?;
                    if !command_is_available("ollama") {
                        anyhow::bail!(ollama_download_guidance());
                    }
                    eprintln!("Starting Coach's private AI...");
                    start_ollama(true, true)?;
                }
                CopilotSetupAction::DownloadGuidance => {
                    anyhow::bail!(ollama_download_guidance());
                }
                CopilotSetupAction::Ready | CopilotSetupAction::PullModel => {
                    unreachable!("an unreachable API cannot be ready or pull a model")
                }
            }

            wait_for_ollama(&base_url, OLLAMA_START_TIMEOUT).ok_or_else(|| {
                anyhow::anyhow!(
                    "Coach's private AI did not start. Open Ollama once, then run `minutes coach setup` again. If Ollama is not installed, download it at https://ollama.com/download"
                )
            })?
        }
    };

    if forced_model.is_some() || retune {
        config.copilot.fast_provider = "ollama".into();
    }
    let user_override = configured_copilot_model_override(config, forced_model, retune);
    let hardware = if user_override.is_none() {
        let hardware = detect_coach_hardware()?;
        eprintln!(
            "Found {} GB of memory{}.",
            hardware.ram_gb,
            if hardware.apple_silicon {
                " and Apple silicon"
            } else {
                ""
            }
        );
        hardware
    } else {
        CoachHardware {
            ram_gb: 0,
            apple_silicon: false,
        }
    };
    let mut probe_results = Vec::<CopilotModelProbeResult>::new();

    loop {
        match decide_copilot_model(
            hardware.ram_gb,
            hardware.apple_silicon,
            user_override.as_deref(),
            &probe_results,
        ) {
            CopilotModelDecision::UserOverride { model_tag } => {
                eprintln!("Keeping your chosen Coach model, {model_tag}.");
                ensure_copilot_model_installed(&base_url, &model_tag, &mut models)?;
                let probe =
                    probe_copilot_model(&base_url, &model_tag, config.copilot.target_latency_ms)?;
                if !probe.within_budget {
                    eprintln!(
                        "Your chosen model is ready, though its test took {} ms (first response {} ms).",
                        probe.total_ms, probe.ttft_ms
                    );
                }
                persist_copilot_model(config, &model_tag)?;
                return finish_copilot_setup(&config.copilot);
            }
            CopilotModelDecision::ProbeManifest {
                tier,
                model_tag,
                approx_download_gb,
            } => {
                eprintln!(
                    "Your computer can run a stronger private AI. Setting up the {tier} model (~{approx_download_gb} GB download)…"
                );
                ensure_copilot_model_installed(&base_url, model_tag, &mut models)?;
                eprintln!("Checking how quickly {model_tag} can coach...");
                let probe = match probe_copilot_model(
                    &base_url,
                    model_tag,
                    config.copilot.target_latency_ms,
                ) {
                    Ok(probe) => probe,
                    Err(error) => {
                        tracing::debug!(%error, %model_tag, "Coach manifest model probe failed");
                        eprintln!("That model could not complete Coach's response test. Trying a smaller one...");
                        probe_results.push(CopilotModelProbeResult {
                            model_tag: model_tag.into(),
                            within_budget: false,
                        });
                        continue;
                    }
                };
                eprintln!(
                    "  First response: {} ms; complete nudge: {} ms.",
                    probe.ttft_ms, probe.total_ms
                );
                probe_results.push(CopilotModelProbeResult {
                    model_tag: model_tag.into(),
                    within_budget: probe.within_budget,
                });
                if !probe.within_budget {
                    eprintln!("That model was slower than Coach's target. Trying a smaller one...");
                }
            }
            CopilotModelDecision::SelectedManifest {
                tier, model_tag, ..
            } => {
                persist_copilot_model(config, model_tag)?;
                eprintln!("Coach selected the {tier} model for this computer.");
                return finish_copilot_setup(&config.copilot);
            }
            CopilotModelDecision::NoManifestModelWithinBudget => {
                anyhow::bail!(
                    "None of the reviewed Coach models met the response-time target on this computer. Use `minutes coach setup --model <tag>` to keep a model you choose."
                );
            }
        }
    }
}

const OLLAMA_DEFAULT_BASE_URL: &str = "http://localhost:11434";
const OLLAMA_DOWNLOAD_URL: &str = "https://ollama.com/download";
const OLLAMA_PROBE_TIMEOUT: Duration = Duration::from_secs(2);
const OLLAMA_START_TIMEOUT: Duration = Duration::from_secs(30);
const OLLAMA_SETUP_PREWARM_TIMEOUT: Duration = Duration::from_secs(120);
const COACH_INSTANT_TTFT_MS: u64 = 1_500;
const BYTES_PER_GIB: u64 = 1024 * 1024 * 1024;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct CoachHardware {
    ram_gb: u64,
    apple_silicon: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct CoachLatencyProbe {
    ttft_ms: u64,
    total_ms: u64,
    within_budget: bool,
}

fn configured_copilot_model_override(
    config: &Config,
    forced_model: Option<&str>,
    retune: bool,
) -> Option<String> {
    use minutes_core::config::{copilot_manifest_contains, LEGACY_COPILOT_MODEL};

    if let Some(model) = forced_model
        .map(str::trim)
        .filter(|model| !model.is_empty())
    {
        return Some(model.to_string());
    }
    if retune {
        return None;
    }
    let configured = config.copilot.fast_model.trim();
    let is_legacy = strip_latest_tag(configured).eq_ignore_ascii_case(LEGACY_COPILOT_MODEL);
    (!configured.is_empty() && !is_legacy && !copilot_manifest_contains(configured))
        .then(|| configured.to_string())
}

fn detect_coach_hardware() -> Result<CoachHardware> {
    let total_bytes = detect_total_memory_bytes()?;
    if total_bytes == 0 {
        anyhow::bail!("Coach could not determine this computer's memory.");
    }
    Ok(CoachHardware {
        ram_gb: total_bytes.div_ceil(BYTES_PER_GIB),
        apple_silicon: detect_apple_silicon()?,
    })
}

#[cfg(target_os = "macos")]
fn sysctl_value(name: &str) -> Result<String> {
    let output = std::process::Command::new("/usr/sbin/sysctl")
        .args(["-n", name])
        .stdin(std::process::Stdio::null())
        .output()?;
    if !output.status.success() {
        anyhow::bail!("sysctl {name} failed");
    }
    Ok(String::from_utf8(output.stdout)?.trim().to_string())
}

#[cfg(target_os = "macos")]
fn detect_total_memory_bytes() -> Result<u64> {
    sysctl_value("hw.memsize")?
        .parse::<u64>()
        .map_err(Into::into)
}

#[cfg(target_os = "macos")]
fn detect_apple_silicon() -> Result<bool> {
    Ok(is_apple_silicon_brand(&sysctl_value(
        "machdep.cpu.brand_string",
    )?))
}

#[cfg(any(target_os = "macos", test))]
fn is_apple_silicon_brand(brand: &str) -> bool {
    brand.trim().starts_with("Apple M")
}

#[cfg(target_os = "linux")]
fn detect_total_memory_bytes() -> Result<u64> {
    parse_linux_meminfo_bytes(&std::fs::read_to_string("/proc/meminfo")?)
        .ok_or_else(|| anyhow::anyhow!("/proc/meminfo did not contain MemTotal"))
}

#[cfg(any(target_os = "linux", test))]
fn parse_linux_meminfo_bytes(contents: &str) -> Option<u64> {
    let kib = contents.lines().find_map(|line| {
        let value = line.strip_prefix("MemTotal:")?.trim();
        value.split_whitespace().next()?.parse::<u64>().ok()
    })?;
    kib.checked_mul(1024)
}

#[cfg(target_os = "linux")]
fn detect_apple_silicon() -> Result<bool> {
    Ok(false)
}

#[cfg(windows)]
fn detect_total_memory_bytes() -> Result<u64> {
    use windows_sys::Win32::System::SystemInformation::{GlobalMemoryStatusEx, MEMORYSTATUSEX};

    let mut status: MEMORYSTATUSEX = unsafe { std::mem::zeroed() };
    status.dwLength = std::mem::size_of::<MEMORYSTATUSEX>() as u32;
    if unsafe { GlobalMemoryStatusEx(&mut status) } == 0 {
        return Err(std::io::Error::last_os_error().into());
    }
    Ok(status.ullTotalPhys)
}

#[cfg(windows)]
fn detect_apple_silicon() -> Result<bool> {
    Ok(false)
}

#[cfg(not(any(target_os = "macos", target_os = "linux", windows)))]
fn detect_total_memory_bytes() -> Result<u64> {
    anyhow::bail!("Coach hardware detection is not available on this platform")
}

#[cfg(not(any(target_os = "macos", target_os = "linux", windows)))]
fn detect_apple_silicon() -> Result<bool> {
    Ok(false)
}

fn ensure_copilot_model_installed(
    base_url: &str,
    model_name: &str,
    models: &mut Vec<String>,
) -> Result<()> {
    match decide_copilot_setup(
        true,
        ollama_model_is_present(models, model_name),
        false,
        false,
    ) {
        CopilotSetupAction::Ready => Ok(()),
        CopilotSetupAction::PullModel => {
            eprintln!(
                "Downloading {model_name} for Coach. It runs on your computer, and nothing leaves your machine."
            );
            pull_ollama_model(base_url, model_name)?;
            *models = wait_for_ollama(base_url, Duration::from_secs(5)).ok_or_else(|| {
                anyhow::anyhow!(
                    "Coach downloaded {model_name}, but its private AI stopped responding. Open Ollama, then run `minutes coach setup` again"
                )
            })?;
            if !ollama_model_is_present(models, model_name) {
                anyhow::bail!(
                    "Coach could not find {model_name} after downloading it. Open Ollama, then run `minutes coach setup` again"
                );
            }
            Ok(())
        }
        CopilotSetupAction::StartOllama
        | CopilotSetupAction::InstallWithBrew
        | CopilotSetupAction::DownloadGuidance => {
            unreachable!("a reachable API only needs a model decision")
        }
    }
}

fn probe_copilot_model(
    base_url: &str,
    model_name: &str,
    target_latency_ms: u64,
) -> Result<CoachLatencyProbe> {
    use minutes_core::copilot::{
        BattleCard, CancelToken, CopilotModel, CopilotRequest, CopilotUtterance, MeetingMode,
        ModelStreamEvent, OllamaCopilotModel, StrategyState, StrategyStateDraft,
        TranscriptUpdateKind,
    };
    use std::sync::{Arc, Mutex};

    let model = OllamaCopilotModel::new(base_url, model_name, OLLAMA_SETUP_PREWARM_TIMEOUT);
    model
        .prewarm()
        .map_err(|error| anyhow::anyhow!("Coach could not warm {model_name}: {error}"))?;

    let utterances = [
        "We need to choose the enterprise price today: $120k flat or $90k plus usage.",
        "Procurement says anything above $100k needs CFO approval and adds six weeks.",
        "The remaining decision is the $90k first-year offer and who gets approval before Thursday.",
    ]
    .into_iter()
    .enumerate()
    .map(|(index, text)| CopilotUtterance {
        utterance_sequence: (index + 1) as u64,
        revision: (index + 1) as u64,
        update_kind: TranscriptUpdateKind::Final,
        source: "coach.setup.probe".into(),
        text: text.into(),
        speaker: None,
        speaker_verified: false,
        offset_ms: index as u64 * 10_000,
        duration_ms: 9_000,
    })
    .collect();
    let request = CopilotRequest {
        goal: "Leave with a pricing decision, an owner, and a dated follow-up.".into(),
        mode: MeetingMode::Decision,
        session_epoch: 1,
        evidence_revision: 3,
        evidence_utterance_sequence: 3,
        evidence_utterance_revision: 3,
        update_kind: TranscriptUpdateKind::Final,
        utterances,
        battle_card: BattleCard {
            rendered: "Procurement needs a named owner before Thursday.".into(),
            ..BattleCard::default()
        },
        strategy_state: StrategyState::from_draft(
            StrategyStateDraft {
                open_threads: vec!["Choose the enterprise price.".into()],
                unmet_goal_items: vec!["No owner or follow-up date is agreed.".into()],
                unresolved_objections: vec!["$120k exceeds the budget envelope.".into()],
                steer_toward: vec!["Close the price, owner, and date.".into()],
            },
            3,
        ),
    };

    let first_token = Arc::new(Mutex::new(None::<std::time::Instant>));
    let first_token_sink = Arc::clone(&first_token);
    let started = std::time::Instant::now();
    let sink = move |event: ModelStreamEvent| {
        if matches!(event, ModelStreamEvent::TextDelta(ref text) if !text.is_empty()) {
            let mut observed = first_token_sink.lock().unwrap();
            observed.get_or_insert_with(std::time::Instant::now);
        }
    };
    model
        .stream_structured(&request, &CancelToken::new(), &sink)
        .map_err(|error| {
            anyhow::anyhow!("Coach model {model_name} failed its response test: {error}")
        })?;
    let completed = std::time::Instant::now();
    let total_ms = duration_ms(completed.duration_since(started));
    let ttft_ms = first_token
        .lock()
        .unwrap()
        .map(|observed| duration_ms(observed.duration_since(started)))
        .unwrap_or(total_ms);
    let total_budget_ms = target_latency_ms.max(250);
    let ttft_budget_ms = total_budget_ms.min(COACH_INSTANT_TTFT_MS);
    Ok(CoachLatencyProbe {
        ttft_ms,
        total_ms,
        within_budget: ttft_ms <= ttft_budget_ms && total_ms <= total_budget_ms,
    })
}

fn duration_ms(duration: Duration) -> u64 {
    duration.as_millis().min(u128::from(u64::MAX)) as u64
}

fn persist_copilot_model(config: &mut Config, model_name: &str) -> Result<()> {
    config.copilot.fast_model = model_name.into();
    config.save().map_err(|error| {
        anyhow::anyhow!(
            "Coach selected {model_name}, but could not save it to {}: {error}",
            Config::config_path().display()
        )
    })
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum CopilotSetupAction {
    Ready,
    PullModel,
    StartOllama,
    InstallWithBrew,
    DownloadGuidance,
}

fn decide_copilot_setup(
    api_reachable: bool,
    model_present: bool,
    brew_present: bool,
    cli_present: bool,
) -> CopilotSetupAction {
    if api_reachable {
        if model_present {
            CopilotSetupAction::Ready
        } else {
            CopilotSetupAction::PullModel
        }
    } else if cli_present {
        CopilotSetupAction::StartOllama
    } else if brew_present {
        CopilotSetupAction::InstallWithBrew
    } else {
        CopilotSetupAction::DownloadGuidance
    }
}

#[derive(Debug, Deserialize)]
struct OllamaTagsResponse {
    #[serde(default)]
    models: Vec<OllamaTag>,
}

#[derive(Debug, Deserialize)]
struct OllamaTag {
    #[serde(default)]
    name: String,
    #[serde(default)]
    model: String,
}

#[derive(Debug, Deserialize)]
struct OllamaPullFrame {
    #[serde(default)]
    status: String,
    completed: Option<u64>,
    total: Option<u64>,
    error: Option<String>,
}

fn copilot_ollama_base_url() -> String {
    std::env::var("OLLAMA_HOST")
        .ok()
        .filter(|value| !value.trim().is_empty())
        .unwrap_or_else(|| OLLAMA_DEFAULT_BASE_URL.into())
        .trim_end_matches('/')
        .to_string()
}

fn ollama_probe_agent(timeout: Duration) -> ureq::Agent {
    ureq::Agent::new_with_config(
        ureq::config::Config::builder()
            .timeout_global(Some(timeout))
            .http_status_as_error(false)
            .build(),
    )
}

fn ollama_pull_agent() -> ureq::Agent {
    ureq::Agent::new_with_config(
        ureq::config::Config::builder()
            .http_status_as_error(false)
            .build(),
    )
}

fn probe_ollama_models(
    base_url: &str,
    timeout: Duration,
) -> std::result::Result<Vec<String>, String> {
    let url = format!("{base_url}/api/tags");
    let mut response = ollama_probe_agent(timeout)
        .get(&url)
        .call()
        .map_err(|error| error.to_string())?;
    if response.status().as_u16() != 200 {
        let status = response.status().as_u16();
        let body = response.body_mut().read_to_string().unwrap_or_default();
        return Err(format!("Ollama HTTP {status}: {body}"));
    }
    let body = response
        .body_mut()
        .read_to_string()
        .map_err(|error| error.to_string())?;
    parse_ollama_model_tags(&body)
}

fn parse_ollama_model_tags(body: &str) -> std::result::Result<Vec<String>, String> {
    let response: OllamaTagsResponse =
        serde_json::from_str(body).map_err(|error| error.to_string())?;
    let mut models = Vec::new();
    for tag in response.models {
        for name in [tag.name, tag.model] {
            let name = name.trim();
            if !name.is_empty() && !models.iter().any(|existing| existing == name) {
                models.push(name.to_string());
            }
        }
    }
    Ok(models)
}

fn ollama_model_is_present(models: &[String], requested: &str) -> bool {
    let requested = requested.trim();
    models.iter().any(|available| {
        let available = available.trim();
        available == requested
            || strip_latest_tag(available).eq_ignore_ascii_case(strip_latest_tag(requested))
    })
}

fn strip_latest_tag(model: &str) -> &str {
    model.strip_suffix(":latest").unwrap_or(model)
}

fn command_is_available(program: &str) -> bool {
    std::process::Command::new(program)
        .arg("--version")
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .status()
        .is_ok()
}

fn start_ollama(cli_present: bool, brew_present: bool) -> Result<()> {
    if cli_present && brew_present {
        let brew_start = run_copilot_setup_step(
            "brew",
            &["services", "start", "ollama"],
            "Homebrew could not start Ollama",
        );
        if brew_start.is_ok() {
            return Ok(());
        }
        tracing::debug!("Homebrew could not start Ollama; trying the Ollama app directly");
    }

    std::process::Command::new("ollama")
        .arg("serve")
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .spawn()
        .map(|_| ())
        .map_err(|error| {
            tracing::debug!(%error, "Coach could not start Ollama directly");
            anyhow::anyhow!(
                "Coach could not start its private AI. Open Ollama once, then run `minutes coach setup` again"
            )
        })
}

fn wait_for_ollama(base_url: &str, timeout: Duration) -> Option<Vec<String>> {
    let deadline = std::time::Instant::now() + timeout;
    loop {
        if let Ok(models) = probe_ollama_models(base_url, OLLAMA_PROBE_TIMEOUT) {
            return Some(models);
        }
        if std::time::Instant::now() >= deadline {
            return None;
        }
        std::thread::sleep(Duration::from_millis(500));
    }
}

fn pull_ollama_model(base_url: &str, model_name: &str) -> Result<()> {
    let url = format!("{base_url}/api/pull");
    let body = serde_json::json!({
        "name": model_name,
        "stream": true,
    });
    let mut response = ollama_pull_agent()
        .post(&url)
        .header("Content-Type", "application/json")
        .send_json(&body)
        .map_err(|error| {
            tracing::debug!(%error, "Coach model download request failed");
            anyhow::anyhow!(
                "Coach could not download {model_name}. Check your internet connection, then run `minutes coach setup` again"
            )
        })?;
    if response.status().as_u16() >= 400 {
        let status = response.status().as_u16();
        let response_body = response.body_mut().read_to_string().unwrap_or_default();
        tracing::debug!(status, body = %response_body, "Coach model download failed");
        anyhow::bail!(
            "Coach could not download {model_name}. Check your internet connection, then run `minutes coach setup` again"
        );
    }

    let mut response_body = response.into_body();
    let reader = BufReader::new(response_body.as_reader());
    let mut last_status = String::new();
    let mut last_percent = None;
    let mut succeeded = false;
    for line in reader.lines() {
        let line = line.map_err(|error| {
            tracing::debug!(%error, "Coach model download stream ended unexpectedly");
            anyhow::anyhow!(
                "Coach's download was interrupted. Check your internet connection, then run `minutes coach setup` again"
            )
        })?;
        if line.trim().is_empty() {
            continue;
        }
        let frame: OllamaPullFrame = serde_json::from_str(&line).map_err(|error| {
            tracing::debug!(%error, %line, "Coach received invalid Ollama download progress");
            anyhow::anyhow!("Coach received an invalid response while downloading {model_name}")
        })?;
        if let Some(error) = frame
            .error
            .as_deref()
            .filter(|error| !error.trim().is_empty())
        {
            tracing::debug!(%error, "Ollama rejected the Coach model download");
            anyhow::bail!("Coach could not download {model_name}: {error}");
        }
        report_ollama_pull_progress(&frame, &mut last_status, &mut last_percent);
        succeeded |= frame.status.eq_ignore_ascii_case("success");
    }

    if !succeeded {
        anyhow::bail!(
            "Coach's download ended before {model_name} was ready. Run `minutes coach setup` again"
        );
    }
    Ok(())
}

fn report_ollama_pull_progress(
    frame: &OllamaPullFrame,
    last_status: &mut String,
    last_percent: &mut Option<u64>,
) {
    let percent = frame
        .completed
        .zip(frame.total)
        .filter(|(_, total)| *total > 0)
        .map(|(completed, total)| completed.saturating_mul(100) / total);
    let status_changed = !frame.status.is_empty() && frame.status != *last_status;
    let percent_changed = percent.is_some_and(|percent| {
        last_percent.is_none_or(|previous| percent == 100 || percent >= previous.saturating_add(5))
    });
    if status_changed || percent_changed {
        if let Some(percent) = percent {
            eprintln!("  {}: {percent}%", frame.status);
        } else if !frame.status.is_empty() {
            eprintln!("  {}", frame.status);
        }
        *last_status = frame.status.clone();
        *last_percent = percent;
    }
}

fn ollama_download_guidance() -> String {
    format!(
        "Coach needs the free Ollama app for its private AI. Download it at {OLLAMA_DOWNLOAD_URL}, open it once, then run `minutes coach setup` again. Coach runs locally, and nothing leaves your machine."
    )
}

fn finish_copilot_setup(config: &minutes_core::config::CopilotConfig) -> Result<()> {
    use minutes_core::copilot::{
        AppleFoundationCopilotModel, CloudCopilotModel, CopilotModel, FastModelRoute,
        OllamaCopilotModel, RoutingPolicy,
    };
    use std::sync::Arc;

    let candidates: Vec<Arc<dyn CopilotModel>> = vec![
        Arc::new(OllamaCopilotModel::new(
            copilot_ollama_base_url(),
            config.fast_model.clone(),
            OLLAMA_SETUP_PREWARM_TIMEOUT,
        )),
        Arc::new(AppleFoundationCopilotModel::new("apple-foundation-model")),
        Arc::new(CloudCopilotModel::new(config.fast_model.clone())),
    ];
    let requested_provider = match config.resolved_fast_provider() {
        "auto-local" => None,
        provider => Some(provider),
    };
    match minutes_core::copilot::route_fast_model(
        candidates,
        requested_provider,
        RoutingPolicy::local_first(config.allow_cloud, 4_096, config.target_latency_ms),
    ) {
        FastModelRoute::Selected { model, detail, .. } => {
            tracing::debug!(%detail, "Coach setup found a ready model");
            if model.provider_name() != "ollama" || model.prewarm().is_ok() {
                clear_copilot_setup_needed()?;
                eprintln!("Coach is ready to use.");
                return Ok(());
            }
        }
        FastModelRoute::SetupRequired { message, probes } => {
            tracing::debug!(%message, ?probes, "Coach setup needs a local model");
            if requested_provider.is_some_and(|provider| provider != "ollama") {
                anyhow::bail!(
                    "The AI selected in Coach settings is not available in this build. Choose Private AI in Settings, then run `minutes coach setup` again"
                );
            }
        }
    }

    anyhow::bail!(
        "Coach's private AI is installed but not ready. Open Ollama, then run `minutes coach setup` again"
    )
}

fn clear_copilot_setup_needed() -> Result<()> {
    let mut status = minutes_core::copilot::read_session_status();
    status.setup_needed = None;
    status.health.last_error = None;
    status.updated_ts = chrono::Utc::now();
    minutes_core::copilot::write_session_status(&status)?;
    Ok(())
}

fn run_copilot_setup_step(program: &str, args: &[&str], user_error: &str) -> Result<()> {
    tracing::debug!(program, ?args, "running Coach setup step");
    let output = std::process::Command::new(program)
        .args(args)
        .output()
        .map_err(|error| {
            tracing::debug!(program, ?args, %error, "Coach setup step could not start");
            anyhow::anyhow!(user_error.to_string())
        })?;
    if !output.status.success() {
        tracing::debug!(
            program,
            ?args,
            status = ?output.status,
            stdout = %String::from_utf8_lossy(&output.stdout),
            stderr = %String::from_utf8_lossy(&output.stderr),
            "Coach setup step failed"
        );
        anyhow::bail!(user_error.to_string());
    }
    Ok(())
}

fn cmd_copilot_feedback(nudge_id: &str, rating: &str) -> Result<()> {
    use minutes_core::copilot::{CopilotFeedback, CopilotFeedbackRequest};

    if !minutes_core::copilot::read_session_status().active {
        anyhow::bail!("no active copilot session to rate");
    }
    let feedback = match rating {
        "helpful" => CopilotFeedback::Helpful,
        "not-helpful" => CopilotFeedback::NotHelpful,
        "dismissed" => CopilotFeedback::Dismissed,
        _ => anyhow::bail!("unsupported feedback rating '{rating}'"),
    };
    minutes_core::copilot::request_feedback(&CopilotFeedbackRequest {
        nudge_id: nudge_id.trim().into(),
        feedback,
    })?;
    eprintln!("Feedback queued for this copilot session.");
    Ok(())
}

fn cmd_events(
    limit: usize,
    event_type: Option<String>,
    since: Option<String>,
    follow: bool,
    since_seq: Option<u64>,
    _config: &Config,
) -> Result<()> {
    if !assistant_policy_allows_restricted_content() {
        anyhow::bail!(
            "event reads and subscriptions are unavailable under the active assistant policy"
        );
    }
    if since.is_some() && since_seq.is_some() {
        anyhow::bail!("use either --since or --since-seq, not both");
    }

    if follow {
        return cmd_events_follow(limit, event_type, since, since_seq);
    }

    let since_dt = parse_events_since(since.as_deref())?;

    let mut events = if let Some(seq) = since_seq {
        minutes_core::events::read_events_since_seq(
            seq,
            if event_type.is_some() {
                None
            } else {
                Some(limit)
            },
        )
    } else {
        minutes_core::events::read_events(
            since_dt,
            if event_type.is_some() {
                None
            } else {
                Some(limit)
            },
        )
    };
    filter_events_by_type(&mut events, event_type.as_deref());
    apply_events_limit(&mut events, limit, since_seq.is_some());
    let json = serde_json::to_string_pretty(&events)?;
    println!("{}", json);
    Ok(())
}

fn cmd_events_follow(
    limit: usize,
    event_type: Option<String>,
    since: Option<String>,
    since_seq: Option<u64>,
) -> Result<()> {
    if !assistant_policy_allows_restricted_content() {
        anyhow::bail!(
            "event reads and subscriptions are unavailable under the active assistant policy"
        );
    }
    let since_dt = parse_events_since(since.as_deref())?;
    let mut cursor = since_seq.unwrap_or(0);

    let mut initial_events = if let Some(seq) = since_seq {
        minutes_core::events::read_events_since_seq(seq, None)
    } else {
        minutes_core::events::read_events(
            since_dt,
            if event_type.is_some() {
                None
            } else {
                Some(limit)
            },
        )
    };
    filter_events_by_type(&mut initial_events, event_type.as_deref());
    apply_events_limit(&mut initial_events, limit, since_seq.is_some());

    for event in &initial_events {
        cursor = cursor.max(event.seq);
        print_event_jsonl(event)?;
    }

    if since_seq.is_none() && initial_events.is_empty() {
        cursor = minutes_core::events::latest_event_seq();
    }

    loop {
        std::thread::sleep(Duration::from_millis(500));
        for event in minutes_core::events::read_events_since_seq(cursor, None) {
            cursor = cursor.max(event.seq);
            if event_matches_type(&event, event_type.as_deref()) {
                print_event_jsonl(&event)?;
            }
        }
    }
}

fn filter_events_by_type(
    events: &mut Vec<minutes_core::events::EventEnvelope>,
    event_type: Option<&str>,
) {
    if let Some(event_type) = event_type {
        events.retain(|event| event_matches_type(event, Some(event_type)));
    }
}

fn apply_events_limit(
    events: &mut Vec<minutes_core::events::EventEnvelope>,
    limit: usize,
    since_seq_mode: bool,
) {
    if events.len() <= limit {
        return;
    }
    if since_seq_mode {
        events.truncate(limit);
    } else {
        let skip = events.len().saturating_sub(limit);
        events.drain(0..skip);
    }
}

fn event_matches_type(
    event: &minutes_core::events::EventEnvelope,
    event_type: Option<&str>,
) -> bool {
    let Some(event_type) = event_type else {
        return true;
    };

    serde_json::to_value(event)
        .ok()
        .and_then(|value| value.get("event_type").cloned())
        .and_then(|value| value.as_str().map(str::to_owned))
        .map(|actual| actual == event_type)
        .unwrap_or(false)
}

#[allow(clippy::too_many_arguments)]
fn cmd_agent_annotate(
    agent_id: String,
    tools: Vec<String>,
    subkind: String,
    meeting_id: Option<String>,
    meeting_path: Option<String>,
    span_start_ms: Option<u64>,
    span_end_ms: Option<u64>,
    body: String,
    citations: Vec<String>,
    confidence: String,
    provenance: Option<String>,
) -> Result<()> {
    use minutes_core::events::{
        append_agent_annotation, AgentAnnotationAgent, AgentAnnotationRequest, AgentAnnotationSpan,
        AgentAnnotationTarget,
    };

    let span = match (span_start_ms, span_end_ms) {
        (Some(start_ms), Some(end_ms)) => Some(AgentAnnotationSpan { start_ms, end_ms }),
        (None, None) => None,
        _ => {
            let error = serde_json::json!({
                "ok": false,
                "error": "invalid_payload",
                "message": "--span-start-ms and --span-end-ms must be provided together",
                "agent_id": agent_id,
                "event_type": minutes_core::events::AGENT_ANNOTATION_EVENT_TYPE,
                "allowlist_path": minutes_core::events::agents_allowlist_path().display().to_string()
            });
            eprintln!("{}", serde_json::to_string_pretty(&error)?);
            std::process::exit(2);
        }
    };

    let provenance = provenance
        .as_deref()
        .map(serde_json::from_str)
        .transpose()
        .map_err(|error| anyhow::anyhow!("invalid --provenance JSON: {error}"))?
        .unwrap_or_else(|| serde_json::json!({}));

    let request = AgentAnnotationRequest {
        agent: AgentAnnotationAgent {
            id: agent_id,
            tools,
        },
        subkind,
        target: AgentAnnotationTarget {
            meeting_id,
            meeting_path,
            span,
        },
        body,
        citations,
        confidence,
        provenance,
    };

    match append_agent_annotation(request) {
        Ok(envelope) => {
            println!("{}", serde_json::to_string_pretty(&envelope)?);
            Ok(())
        }
        Err(error) => {
            eprintln!("{}", serde_json::to_string_pretty(&error.to_body())?);
            std::process::exit(2);
        }
    }
}

fn parse_events_since(raw: Option<&str>) -> Result<Option<chrono::DateTime<Local>>> {
    let Some(raw) = raw else {
        return Ok(None);
    };

    if let Ok(parsed) = chrono::DateTime::parse_from_rfc3339(raw) {
        return Ok(Some(parsed.with_timezone(&Local)));
    }

    if let Ok(date) = chrono::NaiveDate::parse_from_str(raw, "%Y-%m-%d") {
        return Ok(date
            .and_hms_opt(0, 0, 0)
            .and_then(|ndt| chrono::Local.from_local_datetime(&ndt).single()));
    }

    Err(anyhow::anyhow!(
        "invalid --since value '{}' (expected YYYY-MM-DD or RFC3339)",
        raw
    ))
}

fn print_event_jsonl(event: &minutes_core::events::EventEnvelope) -> Result<()> {
    let mut stdout = std::io::stdout().lock();
    writeln!(stdout, "{}", serde_json::to_string(event)?)?;
    stdout.flush()?;
    Ok(())
}

fn cmd_insights(
    kind: Option<String>,
    confidence: Option<String>,
    participant: Option<String>,
    since: Option<String>,
    limit: usize,
    actionable: bool,
) -> Result<()> {
    use minutes_core::events::{InsightConfidence, InsightFilter, InsightKind};

    let since_dt = if let Some(s) = since.as_deref() {
        match chrono::NaiveDate::parse_from_str(s, "%Y-%m-%d") {
            Ok(d) => d
                .and_hms_opt(0, 0, 0)
                .and_then(|ndt| chrono::Local.from_local_datetime(&ndt).single()),
            Err(e) => {
                eprintln!("warning: invalid date '{}' (expected YYYY-MM-DD): {}", s, e);
                None
            }
        }
    } else {
        None
    };

    let kind_filter = match kind.as_deref() {
        Some("decision") => Some(InsightKind::Decision),
        Some("commitment") => Some(InsightKind::Commitment),
        Some("question") => Some(InsightKind::Question),
        Some(other) => {
            eprintln!("warning: unknown insight kind '{}', showing all", other);
            None
        }
        None => None,
    };

    let min_confidence = if actionable {
        Some(InsightConfidence::Strong)
    } else {
        confidence.as_deref().map(|c| match c {
            "tentative" => InsightConfidence::Tentative,
            "inferred" => InsightConfidence::Inferred,
            "strong" => InsightConfidence::Strong,
            "explicit" => InsightConfidence::Explicit,
            other => {
                eprintln!("warning: unknown confidence '{}', showing all", other);
                InsightConfidence::Tentative
            }
        })
    };

    let filter = InsightFilter {
        kind: kind_filter,
        min_confidence,
        participant,
        since: since_dt,
        limit: Some(limit),
    };

    let insights = minutes_core::events::read_insights(&filter);
    let output: Vec<serde_json::Value> = insights
        .into_iter()
        .map(|(ts, insight, meeting_title)| {
            serde_json::json!({
                "timestamp": ts.to_rfc3339(),
                "meeting_title": meeting_title,
                "kind": insight.kind,
                "content": insight.content,
                "confidence": insight.confidence,
                "participants": insight.participants,
                "owner": insight.owner,
                "deadline": insight.deadline,
                "topic": insight.topic,
                "source_meeting": insight.source_meeting,
            })
        })
        .collect();

    let json = serde_json::to_string_pretty(&output)?;
    println!("{}", json);
    Ok(())
}

fn cmd_context(action: ContextAction, config: &Config) -> Result<()> {
    match action {
        ContextAction::Status {
            session,
            path,
            json,
        } => cmd_context_status(session.as_deref(), path.as_deref(), json, config),
        ContextAction::Screen {
            session,
            path,
            at,
            limit,
            json,
        } => cmd_context_screen(
            session.as_deref(),
            path.as_deref(),
            at.as_deref(),
            limit,
            json,
            config,
        ),
        ContextAction::ActivitySummary {
            session,
            path,
            start,
            end,
            json,
        } => cmd_context_activity_summary(
            session.as_deref(),
            path.as_deref(),
            start.as_deref(),
            end.as_deref(),
            json,
            config,
        ),
        ContextAction::Search {
            query,
            path,
            limit,
            json,
        } => cmd_context_search(&query, path.as_deref(), limit, json, config),
        ContextAction::GetMoment {
            session,
            path,
            at,
            before_minutes,
            after_minutes,
            json,
        } => cmd_context_get_moment(
            session.as_deref(),
            path.as_deref(),
            at.as_deref(),
            before_minutes,
            after_minutes,
            json,
            config,
        ),
    }
}

fn parse_rfc3339_local(raw: &str) -> Result<chrono::DateTime<Local>> {
    let parsed = chrono::DateTime::parse_from_rfc3339(raw)?;
    Ok(parsed.with_timezone(&Local))
}

fn resolve_context_session(
    session: Option<&str>,
    path: Option<&Path>,
) -> Result<Option<minutes_core::context_store::ContextSession>> {
    let by_session = session
        .map(minutes_core::context_store::get_session)
        .transpose()?
        .flatten();
    let by_path = if let Some(path) = path {
        let canonical = path
            .canonicalize()
            .unwrap_or_else(|_| path.to_path_buf())
            .display()
            .to_string();
        if let Some(session) = minutes_core::context_store::get_session_for_artifact(&canonical)? {
            Some(session)
        } else {
            let original = path.display().to_string();
            minutes_core::context_store::get_session_for_artifact(&original)?
        }
    } else {
        None
    };

    if let (Some(by_session), Some(by_path)) = (&by_session, &by_path) {
        if by_session.id != by_path.id {
            anyhow::bail!("the requested context session does not match the linked meeting path");
        }
    }

    Ok(by_session.or(by_path))
}

struct AuthorizedContextSource {
    session_id: String,
    source: minutes_core::search::AuthorizedMeetingSnapshot,
    receipt: ContextSourceAuthorization,
}

#[derive(Debug)]
struct ContextMarkdownSourceRevision {
    path: PathBuf,
    sha256: String,
}

fn require_assistant_context_path(path: Option<&Path>) -> Result<()> {
    if !assistant_policy_allows_restricted_content() && path.is_none() {
        anyhow::bail!("assistant context reads require an exact linked normal meeting path");
    }
    Ok(())
}

fn markdown_source_revisions_for_session(
    session_id: &str,
) -> Result<Vec<ContextMarkdownSourceRevision>> {
    let mut revisions = Vec::new();
    for link in minutes_core::context_store::list_links_for_session(session_id)? {
        if link.kind != minutes_core::context_store::ContextLinkKind::MarkdownArtifact {
            continue;
        }
        let target_path = PathBuf::from(link.target)
            .canonicalize()
            .map_err(|_| anyhow::anyhow!("linked meeting source is unavailable"))?;
        let source_path = link
            .metadata
            .get("source_path")
            .and_then(|value| value.as_str())
            .filter(|value| !value.trim().is_empty())
            .ok_or_else(|| anyhow::anyhow!("linked meeting source has no trusted revision"))?;
        // `source_path` was canonical at link time. Do not canonicalize it
        // again here: a same-path symlink replacement must not rewrite the
        // persisted association to a different live inode/path.
        let source_path = PathBuf::from(source_path);
        let source_sha256 = link
            .metadata
            .get("source_sha256")
            .and_then(|value| value.as_str())
            .filter(|value| value.len() == 64 && value.bytes().all(|byte| byte.is_ascii_hexdigit()))
            .ok_or_else(|| anyhow::anyhow!("linked meeting source has no trusted revision"))?;
        if target_path != source_path {
            anyhow::bail!("linked meeting source revision does not match its artifact");
        }
        revisions.push(ContextMarkdownSourceRevision {
            path: source_path,
            sha256: source_sha256.to_ascii_lowercase(),
        });
    }
    Ok(revisions)
}

fn authorize_context_source(
    session: &minutes_core::context_store::ContextSession,
    requested_path: Option<&Path>,
    config: &Config,
) -> Result<Option<AuthorizedContextSource>> {
    if assistant_policy_allows_restricted_content() {
        return Ok(None);
    }
    let requested_path = requested_path.ok_or_else(|| {
        anyhow::anyhow!("assistant context reads require an exact linked normal meeting path")
    })?;
    let source = read_direct_meeting(requested_path, config)?;
    let linked = markdown_source_revisions_for_session(&session.id)?;
    let current_sha256 = minutes_core::policy_fs::content_sha256_hex(source.content.as_bytes());
    if linked.len() != 1 || linked[0].path != source.path || linked[0].sha256 != current_sha256 {
        anyhow::bail!("context session is not bound to exactly one authorized meeting source");
    }
    let receipt = ContextSourceAuthorization {
        session_id: session.id.clone(),
        path: minutes_core::policy_fs::canonical_path_wire(&source.path),
        sha256: linked[0].sha256.clone(),
    };
    Ok(Some(AuthorizedContextSource {
        session_id: session.id.clone(),
        source,
        receipt,
    }))
}

fn reauthorize_context_source_exact(
    authorized: Option<&AuthorizedContextSource>,
    config: &Config,
) -> Result<()> {
    let Some(authorized) = authorized else {
        return Ok(());
    };
    reauthorize_direct_meeting_exact(&authorized.source, config)?;
    let linked = markdown_source_revisions_for_session(&authorized.session_id)?;
    if linked.len() != 1
        || linked[0].path != authorized.source.path
        || linked[0].sha256 != authorized.receipt.sha256
    {
        anyhow::bail!("context source association changed before output");
    }
    Ok(())
}

fn resolve_context_session_or_latest(
    session: Option<&str>,
    path: Option<&Path>,
) -> Result<Option<minutes_core::context_store::ContextSession>> {
    match resolve_context_session(session, path)? {
        Some(session) => Ok(Some(session)),
        None if session.is_some() || path.is_some() => {
            anyhow::bail!("the requested context session or linked path was not found")
        }
        None => Ok(minutes_core::context_store::latest_context_session()?),
    }
}

fn cmd_context_status(
    session: Option<&str>,
    path: Option<&Path>,
    json: bool,
    config: &Config,
) -> Result<()> {
    require_assistant_context_path(path)?;
    let session = resolve_context_session_or_latest(session, path)?;
    let authorized = session
        .as_ref()
        .map(|session| authorize_context_source(session, path, config))
        .transpose()?
        .flatten();
    let status = if let Some(session) = &session {
        minutes_core::context_store::screen_context_status_for_session(&session.id)?
            .unwrap_or_default()
    } else {
        minutes_core::context_store::ScreenContextStatus::default()
    };
    let mut output = serde_json::json!({
        "session": session,
        "screen_context": status,
        "desktop_context": {
            "configured": minutes_core::config::Config::load().desktop_context.enabled,
            "note": "Desktop context contains app/window metadata, not screen pixels."
        }
    });
    if let Some(authorized) = &authorized {
        output["source_authorization"] = serde_json::to_value(&authorized.receipt)?;
    }
    let rendered = serde_json::to_string_pretty(&output)?;
    reauthorize_context_source_exact(authorized.as_ref(), config)?;
    if !json {
        eprintln!(
            "Screen context: {} ({} successful captures)",
            serde_json::to_string(&status.state)?.trim_matches('"'),
            status.successful_capture_count
        );
    }
    println!("{}", rendered);
    Ok(())
}

fn cmd_context_screen(
    session: Option<&str>,
    path: Option<&Path>,
    at: Option<&str>,
    limit: usize,
    json: bool,
    config: &Config,
) -> Result<()> {
    require_assistant_context_path(path)?;
    let anchor = at.map(parse_rfc3339_local).transpose()?;
    let explicitly_selected = session.is_some() || path.is_some();
    let resolved = if let Some(session) = resolve_context_session(session, path)? {
        Some(session)
    } else if explicitly_selected {
        anyhow::bail!("the requested context session or linked path was not found");
    } else if let Some(anchor) = anchor {
        minutes_core::context_store::get_session_covering_time(anchor)?
    } else {
        minutes_core::context_store::latest_context_session()?
    };
    let Some(session) = resolved else {
        anyhow::bail!("no context session is available");
    };
    let authorized = authorize_context_source(&session, path, config)?;
    let result = minutes_core::context_store::get_screen_context(&session.id, anchor, limit)?;
    let output = ContextScreenOutput {
        result,
        source_authorization: authorized
            .as_ref()
            .map(|authorized| authorized.receipt.clone()),
    };
    let rendered = serde_json::to_string_pretty(&output)?;
    reauthorize_context_source_exact(authorized.as_ref(), config)?;
    if !json {
        eprintln!(
            "Screen context: {} — {} verified image(s)",
            serde_json::to_string(&output.result.status.state)?.trim_matches('"'),
            output.result.images.len()
        );
        if let Some(reason) = &output.result.reason {
            eprintln!("  {reason}");
        }
    }
    println!("{}", rendered);
    Ok(())
}

fn summarize_counts(values: impl Iterator<Item = Option<String>>) -> Vec<ContextCount> {
    let mut counts = std::collections::HashMap::<String, usize>::new();
    for value in values.flatten() {
        let trimmed = value.trim();
        if trimmed.is_empty() {
            continue;
        }
        *counts.entry(trimmed.to_string()).or_insert(0) += 1;
    }
    let mut pairs = counts
        .into_iter()
        .map(|(name, count)| ContextCount { name, count })
        .collect::<Vec<_>>();
    pairs.sort_by(|a, b| b.count.cmp(&a.count).then_with(|| a.name.cmp(&b.name)));
    pairs.truncate(10);
    pairs
}

fn assistant_safe_context_links(
    links: Vec<minutes_core::context_store::ContextLink>,
) -> Vec<minutes_core::context_store::ContextLink> {
    if assistant_policy_allows_restricted_content() {
        return links;
    }
    links
        .into_iter()
        .filter(|link| {
            matches!(
                link.kind,
                minutes_core::context_store::ContextLinkKind::MarkdownArtifact
            )
        })
        .collect()
}

fn cmd_context_activity_summary(
    session: Option<&str>,
    path: Option<&Path>,
    start: Option<&str>,
    end: Option<&str>,
    json: bool,
    config: &Config,
) -> Result<()> {
    require_assistant_context_path(path)?;
    let resolved_session = resolve_context_session(session, path)?;
    if resolved_session.is_none() && (session.is_some() || path.is_some()) {
        anyhow::bail!("the requested context session or linked path was not found");
    }
    let authorized = resolved_session
        .as_ref()
        .map(|session| authorize_context_source(session, path, config))
        .transpose()?
        .flatten();

    let (events, links, window_start, window_end) = if let Some(session_row) = &resolved_session {
        let events =
            minutes_core::context_store::list_events_for_session(&session_row.id, None, None)?;
        let links = assistant_safe_context_links(
            minutes_core::context_store::list_links_for_session(&session_row.id)?,
        );
        let start = session_row.started_at;
        let end = session_row.ended_at.unwrap_or_else(Local::now);
        (events, links, start, end)
    } else {
        let start_dt = start.map(parse_rfc3339_local).transpose()?.ok_or_else(|| {
            anyhow::anyhow!("provide --session, --path, or both --start and --end")
        })?;
        let end_dt = end.map(parse_rfc3339_local).transpose()?.ok_or_else(|| {
            anyhow::anyhow!("provide --session, --path, or both --start and --end")
        })?;
        let events = minutes_core::context_store::list_events_in_window(start_dt, end_dt)?;
        (events, vec![], start_dt, end_dt)
    };

    let output = ContextSummaryOutput {
        session: resolved_session,
        links,
        top_apps: summarize_counts(events.iter().map(|e| e.app_name.clone())),
        top_windows: summarize_counts(events.iter().map(|e| e.window_title.clone())),
        events,
        window: ContextWindow {
            start: window_start.to_rfc3339(),
            end: window_end.to_rfc3339(),
        },
        source_authorization: authorized
            .as_ref()
            .map(|authorized| authorized.receipt.clone()),
    };
    let rendered = serde_json::to_string_pretty(&output)?;
    reauthorize_context_source_exact(authorized.as_ref(), config)?;

    if json {
        println!("{}", rendered);
        return Ok(());
    }

    eprintln!(
        "Desktop context summary: {} → {}",
        output.window.start, output.window.end
    );
    if let Some(session_row) = &output.session {
        eprintln!(
            "  session: {} [{} / {}]",
            session_row.id,
            serde_json::to_string(&session_row.session_type)?,
            serde_json::to_string(&session_row.state)?
        );
    }
    if !output.top_apps.is_empty() {
        eprintln!(
            "  top apps: {}",
            output
                .top_apps
                .iter()
                .map(|entry| format!("{} ({})", entry.name, entry.count))
                .collect::<Vec<_>>()
                .join(", ")
        );
    }
    if !output.top_windows.is_empty() {
        eprintln!(
            "  top windows: {}",
            output
                .top_windows
                .iter()
                .map(|entry| format!("{} ({})", entry.name, entry.count))
                .collect::<Vec<_>>()
                .join(", ")
        );
    }
    println!("{}", rendered);
    Ok(())
}

fn context_event_matches_query(
    event: &minutes_core::context_store::ContextEvent,
    query: &str,
) -> bool {
    let needle = query.to_ascii_lowercase();
    [
        event.app_name.as_deref(),
        event.bundle_id.as_deref(),
        event.window_title.as_deref(),
        event.url.as_deref(),
        event.domain.as_deref(),
        event.artifact_path.as_deref(),
    ]
    .into_iter()
    .flatten()
    .any(|value| value.to_ascii_lowercase().contains(&needle))
}

fn cmd_context_search(
    query: &str,
    path: Option<&Path>,
    limit: usize,
    json: bool,
    config: &Config,
) -> Result<()> {
    require_assistant_context_path(path)?;
    let (results, authorized) = if let Some(path) = path {
        let session = resolve_context_session(None, Some(path))?
            .ok_or_else(|| anyhow::anyhow!("the linked meeting path was not found"))?;
        let authorized = authorize_context_source(&session, Some(path), config)?;
        let mut results =
            minutes_core::context_store::list_events_for_session(&session.id, None, None)?;
        results.retain(|event| context_event_matches_query(event, query));
        results.sort_by_key(|event| std::cmp::Reverse((event.observed_at, event.id)));
        results.truncate(limit);
        (results, authorized)
    } else {
        (
            minutes_core::context_store::search_events(query, limit)?,
            None,
        )
    };
    let output = ContextSearchOutput {
        results,
        source_authorization: authorized
            .as_ref()
            .map(|authorized| authorized.receipt.clone()),
    };
    let rendered = serde_json::to_string_pretty(&output)?;
    reauthorize_context_source_exact(authorized.as_ref(), config)?;

    if json {
        println!("{}", rendered);
        return Ok(());
    }

    if output.results.is_empty() {
        eprintln!("No desktop-context events found for \"{}\".", query);
        println!("{}", rendered);
        return Ok(());
    }

    eprintln!("Desktop-context matches for \"{}\":", query);
    for event in &output.results {
        eprintln!(
            "  {} — {}{}{}",
            event.observed_at.to_rfc3339(),
            event
                .app_name
                .as_deref()
                .or(event.bundle_id.as_deref())
                .unwrap_or("unknown"),
            event
                .window_title
                .as_deref()
                .map(|title| format!(" :: {}", title))
                .unwrap_or_default(),
            event
                .url
                .as_deref()
                .map(|url| format!(" <{}>", url))
                .unwrap_or_default()
        );
    }
    println!("{}", rendered);
    Ok(())
}

fn cmd_context_get_moment(
    session: Option<&str>,
    path: Option<&Path>,
    at: Option<&str>,
    before_minutes: i64,
    after_minutes: i64,
    json: bool,
    config: &Config,
) -> Result<()> {
    require_assistant_context_path(path)?;
    let resolved_session = resolve_context_session(session, path)?;
    if resolved_session.is_none() && (session.is_some() || path.is_some()) {
        anyhow::bail!("the requested context session or linked path was not found");
    }
    let authorized = resolved_session
        .as_ref()
        .map(|session| authorize_context_source(session, path, config))
        .transpose()?
        .flatten();
    let anchor = if let Some(session_row) = &resolved_session {
        session_row.started_at
    } else if let Some(raw) = at {
        parse_rfc3339_local(raw)?
    } else {
        anyhow::bail!("provide --session, --path, or --at");
    };

    let window_start = anchor - chrono::Duration::minutes(before_minutes);
    let window_end = anchor + chrono::Duration::minutes(after_minutes);
    let events = if let Some(session_row) = &resolved_session {
        minutes_core::context_store::list_events_for_session(
            &session_row.id,
            Some(window_start),
            Some(window_end),
        )?
    } else {
        minutes_core::context_store::list_events_in_window(window_start, window_end)?
    };
    let links = if let Some(session_row) = &resolved_session {
        assistant_safe_context_links(minutes_core::context_store::list_links_for_session(
            &session_row.id,
        )?)
    } else {
        vec![]
    };

    let output = ContextMomentOutput {
        session: resolved_session,
        links,
        events,
        window: ContextWindow {
            start: window_start.to_rfc3339(),
            end: window_end.to_rfc3339(),
        },
        source_authorization: authorized
            .as_ref()
            .map(|authorized| authorized.receipt.clone()),
    };
    let rendered = serde_json::to_string_pretty(&output)?;
    reauthorize_context_source_exact(authorized.as_ref(), config)?;

    if json {
        println!("{}", rendered);
        return Ok(());
    }

    eprintln!(
        "Desktop-context moment window: {} → {}",
        output.window.start, output.window.end
    );
    if let Some(session_row) = &output.session {
        eprintln!("  session: {}", session_row.id);
    }
    for event in &output.events {
        eprintln!(
            "  {} — {}{}",
            event.observed_at.to_rfc3339(),
            event.app_name.as_deref().unwrap_or("unknown"),
            event
                .window_title
                .as_deref()
                .map(|title| format!(" :: {}", title))
                .unwrap_or_default()
        );
    }
    println!("{}", rendered);
    Ok(())
}

// ── Import ──────────────────────────────────────────────────

fn cmd_import(
    from: &str,
    dir: Option<&Path>,
    dry_run: bool,
    verbose: bool,
    config: &Config,
) -> Result<()> {
    if dir.is_none() && looks_like_audio_path(from) {
        let path = Path::new(from);
        if dry_run {
            eprintln!(
                "Would process audio file as a meeting: minutes process \"{}\" --type meeting",
                path.display()
            );
            println!(
                "{}",
                serde_json::to_string_pretty(&serde_json::json!({
                    "status": "dry-run",
                    "file": path.display().to_string(),
                    "content_type": "meeting",
                    "command": format!("minutes process \"{}\" --type meeting", path.display()),
                }))?
            );
            return Ok(());
        }

        eprintln!(
            "Processing audio file via import compatibility path. Preferred command: minutes process \"{}\" --type meeting",
            path.display()
        );
        return cmd_process(path, "meeting", None, None, None, config);
    }

    match from {
        "granola" => import_granola(dir, dry_run, config),
        "text" => {
            let source_dir = dir.ok_or_else(|| {
                anyhow::anyhow!("Text import requires --dir <DIR>; there is no default text archive directory")
            })?;
            import_text(source_dir, dry_run, verbose, config)
        }
        directory if dir.is_none() && Path::new(directory).is_dir() => {
            import_text(Path::new(directory), dry_run, verbose, config)
        }
        other => anyhow::bail!(
            "Unknown import source: {}. Supported sources: granola, text, or an existing directory. To process an audio file, run: minutes process \"{}\" --type meeting",
            other,
            other
        ),
    }
}

fn looks_like_audio_path(value: &str) -> bool {
    Path::new(value)
        .extension()
        .and_then(|ext| ext.to_str())
        .map(|ext| {
            matches!(
                ext.to_ascii_lowercase().as_str(),
                "wav" | "m4a" | "mp3" | "ogg" | "webm" | "mp4" | "mov" | "aac"
            )
        })
        .unwrap_or(false)
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct TextImportSummary {
    imported: usize,
    skipped: usize,
}

fn import_text(source_dir: &Path, dry_run: bool, verbose: bool, config: &Config) -> Result<()> {
    let summary = import_text_files(source_dir, dry_run, verbose, config)?;

    let action = if dry_run { "Would import" } else { "Imported" };
    let json = serde_json::json!({
        "imported": summary.imported,
        "skipped": summary.skipped,
        "source": "text",
        "output_dir": config.output_dir.display().to_string(),
        "dry_run": dry_run,
    });
    println!("{}", serde_json::to_string_pretty(&json)?);
    eprintln!(
        "\n{} {} files ({} skipped)",
        action, summary.imported, summary.skipped
    );

    Ok(())
}

fn import_text_files(
    source_dir: &Path,
    dry_run: bool,
    verbose: bool,
    config: &Config,
) -> Result<TextImportSummary> {
    if !source_dir.is_dir() {
        anyhow::bail!(
            "Text import directory not found or not a directory: {}",
            source_dir.display()
        );
    }

    let output_dir = &config.output_dir;
    std::fs::create_dir_all(output_dir)?;
    let canonical_output_dir = output_dir.canonicalize()?;

    let mut source_files = Vec::new();
    for entry in walkdir::WalkDir::new(source_dir).follow_links(false) {
        let entry = match entry {
            Ok(entry) => entry,
            Err(e) => {
                tracing::warn!(error = %e, "skipping unreadable archive entry");
                continue;
            }
        };
        if entry.file_type().is_file() && is_text_import_extension(entry.path()) {
            source_files.push(entry.into_path());
        }
    }
    source_files.sort();

    let mut imported = 0;
    let mut skipped = 0;
    let mut reserved_filenames = std::collections::HashSet::new();

    for path in source_files {
        if let Some(reason) = text_import_path_skip_reason(&path, source_dir) {
            skipped += 1;
            print_text_import_skip(verbose, reason, &path);
            continue;
        }

        match path.canonicalize() {
            Ok(canonical) if canonical.starts_with(&canonical_output_dir) => {
                skipped += 1;
                print_text_import_skip(verbose, "inside output directory", &path);
                continue;
            }
            Ok(_) => {}
            Err(_) => {
                skipped += 1;
                print_text_import_skip(verbose, "unreadable path", &path);
                continue;
            }
        }

        // One bad file (permissions, non-UTF-8 legacy encoding) must not abort
        // a multi-thousand-file archive run — skip it and keep going.
        let Ok(content) = std::fs::read_to_string(&path) else {
            skipped += 1;
            print_text_import_skip(verbose, "unreadable (IO error or not UTF-8)", &path);
            continue;
        };
        let (frontmatter, body) = minutes_core::markdown::split_frontmatter(&content);
        if !frontmatter.is_empty()
            && minutes_core::markdown::extract_field(frontmatter, "date").is_some()
            && minutes_core::markdown::extract_field(frontmatter, "type").is_some()
        {
            skipped += 1;
            print_text_import_skip(verbose, "already a Minutes meeting", &path);
            continue;
        }

        let stem = path
            .file_stem()
            .and_then(|value| value.to_str())
            .unwrap_or("");
        let Ok(modified) = std::fs::metadata(&path).and_then(|meta| meta.modified()) else {
            skipped += 1;
            print_text_import_skip(verbose, "unreadable metadata", &path);
            continue;
        };
        let date = infer_text_import_date(
            frontmatter,
            body,
            stem,
            chrono::DateTime::<Local>::from(modified),
        );
        let title = infer_text_import_title(frontmatter, body, stem, &date);
        let attendees = infer_text_import_attendees(body);
        let relative_source = path.strip_prefix(source_dir).unwrap_or(&path);

        let base_slug = text_import_slug(&title);
        let date_prefix = &date[..10];
        let base_filename = format!("{date_prefix}-{base_slug}.md");
        let filename = reserve_text_import_filename(&base_filename, &path, &mut reserved_filenames);
        let output_path = output_dir.join(&filename);

        if output_path.exists() {
            skipped += 1;
            print_text_import_skip(verbose, "output exists", &path);
            continue;
        }

        let output = render_text_import(&title, &date, &attendees, relative_source, body)?;

        if dry_run {
            eprintln!("  WOULD IMPORT: {} -> {}", path.display(), filename);
        } else {
            std::fs::write(&output_path, output)?;
            #[cfg(unix)]
            {
                use std::os::unix::fs::PermissionsExt;
                std::fs::set_permissions(&output_path, std::fs::Permissions::from_mode(0o600))?;
            }
            eprintln!("  Imported: {}", filename);
        }
        imported += 1;
    }

    Ok(TextImportSummary { imported, skipped })
}

fn is_text_import_extension(path: &Path) -> bool {
    path.extension()
        .and_then(|extension| extension.to_str())
        .map(|extension| {
            matches!(
                extension.to_ascii_lowercase().as_str(),
                "md" | "markdown" | "txt"
            )
        })
        .unwrap_or(false)
}

fn text_import_path_skip_reason(path: &Path, source_dir: &Path) -> Option<&'static str> {
    let relative = path.strip_prefix(source_dir).unwrap_or(path);
    for component in relative.components() {
        let std::path::Component::Normal(value) = component else {
            continue;
        };
        let value = value.to_string_lossy();
        if value.starts_with('.') {
            return Some("hidden path");
        }
        if value == "processed" || value == "failed" {
            return Some("watcher directory");
        }
    }
    None
}

fn print_text_import_skip(verbose: bool, reason: &str, path: &Path) {
    if verbose {
        eprintln!("  SKIP ({reason}): {}", path.display());
    }
}

fn infer_text_import_date(
    frontmatter: &str,
    body: &str,
    stem: &str,
    modified: chrono::DateTime<Local>,
) -> String {
    minutes_core::markdown::extract_field(frontmatter, "date")
        .and_then(|value| normalize_text_import_date(&value))
        .or_else(|| {
            body.lines().take(10).find_map(|line| {
                line.strip_prefix("Date:")
                    .and_then(|value| normalize_text_import_date(value.trim()))
            })
        })
        .or_else(|| infer_text_import_filename_date(stem))
        .unwrap_or_else(|| modified.format("%Y-%m-%dT%H:%M:%S").to_string())
}

fn normalize_text_import_date(value: &str) -> Option<String> {
    let cleaned = value.trim().trim_matches(['\'', '"']);
    let date_prefix = cleaned.get(..10)?;
    let date = chrono::NaiveDate::parse_from_str(date_prefix, "%Y-%m-%d").ok()?;
    let time = cleaned
        .get(10..)
        .map(|remainder| {
            remainder.trim_start_matches(|character: char| {
                character.is_ascii_whitespace() || character == 'T' || character == '@'
            })
        })
        .and_then(parse_text_import_time_prefix)
        .unwrap_or((0, 0, 0));
    Some(format!(
        "{}T{:02}:{:02}:{:02}",
        date.format("%Y-%m-%d"),
        time.0,
        time.1,
        time.2
    ))
}

fn parse_text_import_time_prefix(value: &str) -> Option<(u32, u32, u32)> {
    let bytes = value.as_bytes();
    let (hour, minute, second) = if bytes.len() >= 8
        && bytes[2] == b':'
        && bytes[5] == b':'
        && bytes[..2].iter().all(u8::is_ascii_digit)
        && bytes[3..5].iter().all(u8::is_ascii_digit)
        && bytes[6..8].iter().all(u8::is_ascii_digit)
    {
        (
            value[..2].parse().ok()?,
            value[3..5].parse().ok()?,
            value[6..8].parse().ok()?,
        )
    } else if bytes.len() >= 5
        && matches!(bytes[2], b':' | b'-')
        && bytes[..2].iter().all(u8::is_ascii_digit)
        && bytes[3..5].iter().all(u8::is_ascii_digit)
    {
        (value[..2].parse().ok()?, value[3..5].parse().ok()?, 0)
    } else if bytes.len() >= 4 && bytes[..4].iter().all(u8::is_ascii_digit) {
        (value[..2].parse().ok()?, value[2..4].parse().ok()?, 0)
    } else {
        return None;
    };

    if hour < 24 && minute < 60 && second < 60 {
        Some((hour, minute, second))
    } else {
        None
    }
}

fn infer_text_import_filename_date(stem: &str) -> Option<String> {
    let bytes = stem.as_bytes();
    for start in 0..bytes.len() {
        if let Some(date) = parse_dashed_filename_date(stem, start) {
            return Some(date);
        }
        if let Some(date) = parse_compact_filename_date(stem, start) {
            return Some(date);
        }
    }
    None
}

fn parse_dashed_filename_date(stem: &str, start: usize) -> Option<String> {
    let candidate = stem.get(start..start + 10)?;
    let date = chrono::NaiveDate::parse_from_str(candidate, "%Y-%m-%d").ok()?;
    let time = adjacent_text_import_time(stem, start, start + 10).unwrap_or((0, 0, 0));
    Some(format!(
        "{}T{:02}:{:02}:{:02}",
        date.format("%Y-%m-%d"),
        time.0,
        time.1,
        time.2
    ))
}

fn parse_compact_filename_date(stem: &str, start: usize) -> Option<String> {
    let candidate = stem.get(start..start + 8)?;
    if !candidate.starts_with("19") && !candidate.starts_with("20") {
        return None;
    }
    let date = chrono::NaiveDate::parse_from_str(candidate, "%Y%m%d").ok()?;
    let time = adjacent_text_import_time(stem, start, start + 8).unwrap_or((0, 0, 0));
    Some(format!(
        "{}T{:02}:{:02}:{:02}",
        date.format("%Y-%m-%d"),
        time.0,
        time.1,
        time.2
    ))
}

fn adjacent_text_import_time(
    stem: &str,
    date_start: usize,
    date_end: usize,
) -> Option<(u32, u32, u32)> {
    if let Some(after) = stem.get(date_end..) {
        let after = after
            .strip_prefix(|character: char| matches!(character, 'T' | '-' | '_' | ' '))
            .unwrap_or(after);
        if let Some(time) = parse_text_import_time_prefix(after) {
            return Some(time);
        }
    }

    let before = stem.get(..date_start)?;
    let before = before
        .strip_suffix(|character: char| matches!(character, 'T' | '-' | '_' | ' '))
        .unwrap_or(before);
    if before.len() >= 5 {
        if let Some(time) = before
            .get(before.len() - 5..)
            .and_then(parse_text_import_time_prefix)
        {
            return Some(time);
        }
    }
    if before.len() >= 4 {
        return before
            .get(before.len() - 4..)
            .and_then(parse_text_import_time_prefix);
    }
    None
}

fn infer_text_import_title(frontmatter: &str, body: &str, stem: &str, date: &str) -> String {
    if let Some(title) = minutes_core::markdown::extract_field(frontmatter, "title")
        .filter(|title| !title.trim().is_empty())
    {
        return title;
    }

    if let Some(title) = body.lines().find_map(|line| line.strip_prefix("# ")) {
        let title = title.trim();
        let title = title.strip_prefix("Meeting:").unwrap_or(title).trim();
        if !title.is_empty() {
            return title.to_string();
        }
    }

    if is_date_only_text_import_stem(stem) {
        return format!("Imported note {}", &date[..10]);
    }

    let title = stem.replace(['-', '_'], " ");
    let title = title.trim();
    if title.is_empty() {
        "Imported note".to_string()
    } else {
        title.to_string()
    }
}

fn is_date_only_text_import_stem(stem: &str) -> bool {
    let stem = stem.trim();
    for date_len in [10, 8] {
        let valid_date = if date_len == 10 {
            parse_dashed_filename_date(stem, 0).is_some()
        } else {
            parse_compact_filename_date(stem, 0).is_some()
        };
        if !valid_date || stem.len() < date_len {
            continue;
        }
        let remainder = &stem[date_len..];
        if remainder.is_empty() {
            return true;
        }
        let remainder = remainder
            .strip_prefix(|character: char| matches!(character, 'T' | '-' | '_' | ' '))
            .unwrap_or(remainder);
        let consumed = if remainder.as_bytes().get(2) == Some(&b'-') {
            5
        } else {
            4
        };
        if remainder.len() == consumed && parse_text_import_time_prefix(remainder).is_some() {
            return true;
        }
    }
    false
}

fn infer_text_import_attendees(body: &str) -> Vec<String> {
    body.lines()
        .take(10)
        .find_map(|line| {
            line.strip_prefix("Attendees:")
                .or_else(|| line.strip_prefix("Participants:"))
        })
        .map(|value| minutes_core::markdown::parse_attendees_raw(value.trim()))
        .unwrap_or_default()
}

fn text_import_slug(value: &str) -> String {
    value
        .to_lowercase()
        .chars()
        .map(|character| {
            if character.is_alphanumeric() || character == ' ' {
                character
            } else {
                ' '
            }
        })
        .collect::<String>()
        .split_whitespace()
        .collect::<Vec<_>>()
        .join("-")
}

fn reserve_text_import_filename(
    base_filename: &str,
    source_path: &Path,
    reserved: &mut std::collections::HashSet<String>,
) -> String {
    if reserved.insert(base_filename.to_string()) {
        return base_filename.to_string();
    }

    let base = base_filename.strip_suffix(".md").unwrap_or(base_filename);
    let parent_slug = source_path
        .parent()
        .and_then(Path::file_name)
        .and_then(|value| value.to_str())
        .map(text_import_slug)
        .filter(|value| !value.is_empty())
        .unwrap_or_else(|| "archive".to_string());
    let parent_filename = format!("{base}-{parent_slug}.md");
    if reserved.insert(parent_filename.clone()) {
        return parent_filename;
    }

    for suffix in 2.. {
        let filename = format!("{base}-{parent_slug}-{suffix}.md");
        if reserved.insert(filename.clone()) {
            return filename;
        }
    }
    unreachable!()
}

fn render_text_import(
    title: &str,
    date: &str,
    attendees: &[String],
    relative_source: &Path,
    body: &str,
) -> Result<String> {
    let mut output = String::new();
    output.push_str("---\n");
    output.push_str(&format!("title: {}\n", serde_json::to_string(title)?));
    output.push_str("type: meeting\n");
    output.push_str(&format!("date: {date}\n"));
    output.push_str("source: text-import\n");
    if !attendees.is_empty() {
        output.push_str("attendees:\n");
        for attendee in attendees {
            output.push_str(&format!("  - {}\n", serde_json::to_string(attendee)?));
        }
    }
    output.push_str(&format!(
        "imported_from: {}\n",
        serde_json::to_string(&relative_source.to_string_lossy())?
    ));
    output.push_str("---\n\n");

    let has_transcript_heading = body
        .lines()
        .any(|line| line.trim_end_matches('\r') == "## Transcript");
    if !has_transcript_heading {
        output.push_str("## Transcript\n\n");
    }
    output.push_str(body.trim_end_matches(['\r', '\n']));
    output.push('\n');
    Ok(output)
}

fn import_granola(dir: Option<&Path>, dry_run: bool, config: &Config) -> Result<()> {
    let source_dir = dir.map(PathBuf::from).unwrap_or_else(|| {
        dirs::home_dir()
            .unwrap_or_else(|| PathBuf::from("/tmp"))
            .join(".granola-archivist")
            .join("output")
    });

    if !source_dir.exists() {
        anyhow::bail!(
            "Granola export directory not found: {}\n\
             Export your Granola meetings into it first (see \"Switching from Granola?\" in \
             the README for the granola-cli route), or pass an existing export dir with --dir",
            source_dir.display()
        );
    }

    let output_dir = &config.output_dir;
    std::fs::create_dir_all(output_dir)?;

    let mut imported = 0;
    let mut skipped = 0;

    for entry in std::fs::read_dir(&source_dir)? {
        let entry = entry?;
        let path = entry.path();

        if path.extension().and_then(|e| e.to_str()) != Some("md") {
            continue;
        }

        let content = std::fs::read_to_string(&path)?;

        // Parse Granola format
        let title = content
            .lines()
            .find(|l| l.starts_with("# Meeting:"))
            .map(|l| l.trim_start_matches("# Meeting:").trim().to_string())
            .unwrap_or_else(|| "Untitled Granola Meeting".into());

        let date = content
            .lines()
            .find(|l| l.starts_with("Date:"))
            .and_then(|l| {
                let raw = l.trim_start_matches("Date:").trim();
                // Parse "2026-01-19 @ 20:27" format
                let cleaned = raw.replace(" @ ", "T").replace(" @", "T");
                if cleaned.len() >= 10 {
                    Some(cleaned)
                } else {
                    None
                }
            })
            .unwrap_or_else(|| "2026-01-01T00:00:00".into());

        let attendees_line = content
            .lines()
            .find(|l| l.starts_with("Attendees:"))
            .map(|l| l.trim_start_matches("Attendees:").trim().to_string())
            .unwrap_or_default();
        let attendees = minutes_core::markdown::parse_attendees_raw(&attendees_line);

        // Extract notes and transcript sections
        let notes_section = extract_section(&content, "## Your Notes");
        let transcript_section = extract_section(&content, "## Transcript");

        // Build the output filename
        let date_prefix = &date[..10.min(date.len())];
        let slug: String = title
            .to_lowercase()
            .chars()
            .map(|c| {
                if c.is_alphanumeric() || c == ' ' {
                    c
                } else {
                    ' '
                }
            })
            .collect::<String>()
            .split_whitespace()
            .collect::<Vec<_>>()
            .join("-");
        let filename = format!("{}-{}.md", date_prefix, slug);
        let output_path = output_dir.join(&filename);

        if output_path.exists() {
            skipped += 1;
            if dry_run {
                eprintln!("  SKIP (exists): {}", filename);
            }
            continue;
        }

        // Build Minutes-format markdown
        let mut output = String::new();
        output.push_str("---\n");
        output.push_str(&format!("title: {}\n", title));
        output.push_str("type: meeting\n");
        output.push_str(&format!("date: {}\n", date));
        output.push_str("source: granola-import\n");
        if !attendees.is_empty() {
            output.push_str("attendees:\n");
            for attendee in &attendees {
                output.push_str(&format!("  - {}\n", serde_json::to_string(attendee)?));
            }
        }
        if !attendees_line.is_empty() && attendees_line != "None" {
            output.push_str(&format!(
                "attendees_raw: {}\n",
                serde_json::to_string(&attendees_line)?
            ));
        }
        output.push_str("---\n\n");

        if let Some(notes) = &notes_section {
            output.push_str("## Notes\n\n");
            output.push_str(notes);
            output.push_str("\n\n");
        }

        if let Some(transcript) = &transcript_section {
            output.push_str("## Transcript\n\n");
            output.push_str(transcript);
            output.push('\n');
        }

        if dry_run {
            eprintln!("  WOULD IMPORT: {} -> {}", path.display(), filename);
        } else {
            std::fs::write(&output_path, &output)?;
            // Set permissions to 0600
            #[cfg(unix)]
            {
                use std::os::unix::fs::PermissionsExt;
                std::fs::set_permissions(&output_path, std::fs::Permissions::from_mode(0o600))?;
            }
            eprintln!("  Imported: {}", filename);
        }

        imported += 1;
    }

    let action = if dry_run { "Would import" } else { "Imported" };
    let json = serde_json::json!({
        "imported": imported,
        "skipped": skipped,
        "source": "granola",
        "output_dir": output_dir.display().to_string(),
        "dry_run": dry_run,
    });
    println!("{}", serde_json::to_string_pretty(&json)?);
    eprintln!(
        "\n{} {} meetings ({} skipped, already exist)",
        action, imported, skipped
    );

    Ok(())
}

fn extract_section(content: &str, heading: &str) -> Option<String> {
    let mut in_section = false;
    let mut section = String::new();

    for line in content.lines() {
        if line.starts_with(heading) {
            in_section = true;
            continue;
        }
        if in_section && line.starts_with("## ") {
            break; // Next section
        }
        if in_section {
            section.push_str(line);
            section.push('\n');
        }
    }

    let trimmed = section.trim().to_string();
    if trimmed.is_empty() {
        None
    } else {
        Some(trimmed)
    }
}

// ── Vault commands ───────────────────────────────────────────

fn cmd_vault_setup(
    path: Option<PathBuf>,
    strategy_override: Option<String>,
    subdir: Option<String>,
    mut config: Config,
) -> Result<()> {
    use minutes_core::vault;

    // Apply custom subdir before any strategy logic uses it
    if let Some(ref sub) = subdir {
        let trimmed = sub.trim_matches('/');
        if trimmed.is_empty() {
            anyhow::bail!("--subdir cannot be empty");
        }
        if Path::new(sub).is_absolute() || sub.contains("..") {
            anyhow::bail!("--subdir must be a relative path without '..' components");
        }
        config.vault.meetings_subdir = trimmed.to_string();
    }

    let vault_path = if let Some(p) = path {
        // Expand ~ to home directory
        let expanded = if p.starts_with("~") {
            dirs::home_dir()
                .unwrap_or_default()
                .join(p.strip_prefix("~").unwrap_or(&p))
        } else {
            p
        };
        if !expanded.exists() {
            anyhow::bail!("path does not exist: {}", expanded.display());
        }
        expanded
    } else {
        // Auto-detect vaults
        eprintln!("Scanning for markdown vaults...\n");
        let vaults = vault::detect_vaults();

        if vaults.is_empty() {
            eprintln!("No Obsidian/Logseq vaults detected.");
            eprintln!("Run with --path to specify your vault location:");
            eprintln!("  minutes vault setup --path ~/Documents/life");
            return Ok(());
        }

        eprintln!("Found {} vault(s):\n", vaults.len());
        for (i, v) in vaults.iter().enumerate() {
            let cloud_note = match &v.cloud {
                Some(provider) => format!(" ({})", provider),
                None => String::new(),
            };
            let tcc_note = if v.tcc_protected {
                " [TCC-protected]"
            } else {
                ""
            };
            eprintln!(
                "  {}. {} — {}{}{}",
                i + 1,
                v.path.display(),
                v.kind,
                cloud_note,
                tcc_note
            );
        }

        if vaults.len() == 1 {
            eprintln!("\nUsing the only vault found.");
            vaults[0].path.clone()
        } else {
            eprintln!("\nRe-run with --path to select a vault:");
            eprintln!("  minutes vault setup --path {}", vaults[0].path.display());
            return Ok(());
        }
    };

    // Analyze the vault path
    let tcc = vault::is_tcc_protected(&vault_path);
    let cloud = vault::is_cloud_synced(&vault_path);
    let recommended = strategy_override
        .as_ref()
        .map(|s| match s.as_str() {
            "symlink" => vault::VaultStrategy::Symlink,
            "copy" => vault::VaultStrategy::Copy,
            "direct" => vault::VaultStrategy::Direct,
            _ => vault::recommend_strategy(&vault_path),
        })
        .unwrap_or_else(|| vault::recommend_strategy(&vault_path));

    eprintln!("\nVault: {}", vault_path.display());
    if let Some(ref provider) = cloud {
        eprintln!("Cloud sync: {} detected", provider);
    }
    if tcc {
        eprintln!("TCC: ~/Documents/ is macOS-protected (terminal needs Full Disk Access)");
    }
    eprintln!("Strategy: {}", recommended);

    // Show explanation
    match recommended {
        vault::VaultStrategy::Symlink => {
            let meetings_link = vault_path.join(&config.vault.meetings_subdir);
            eprintln!(
                "\nCreating symlink: {} → {}",
                meetings_link.display(),
                config.output_dir.display()
            );

            match vault::create_symlink(&meetings_link, &config.output_dir) {
                Ok(()) => {
                    eprintln!("Symlink created successfully.");
                }
                Err(minutes_core::error::VaultError::PermissionDenied(path)) => {
                    eprintln!("\nPermission denied: {}", path);
                    eprintln!("\nmacOS blocks terminal access to this directory.");
                    eprintln!("Options:");
                    eprintln!("  1. Use Minutes.app (Settings > Vault) — no FDA needed");
                    eprintln!("  2. Create the symlink manually:");
                    eprintln!(
                        "     ln -s {} {}",
                        config.output_dir.display(),
                        meetings_link.display()
                    );
                    eprintln!("  3. Grant Full Disk Access to your terminal:");
                    eprintln!("     System Settings > Privacy & Security > Full Disk Access");
                    return Ok(());
                }
                Err(minutes_core::error::VaultError::ExistingDirectory(path)) => {
                    eprintln!("\nDirectory already exists: {}", path);
                    eprintln!("Move or merge it first, then re-run this command.");
                    eprintln!(
                        "  mv {} {}/vault-backup-meetings",
                        path,
                        vault_path.display()
                    );
                    return Ok(());
                }
                Err(e) => return Err(e.into()),
            }
        }
        vault::VaultStrategy::Copy => {
            let dest = vault::vault_meetings_dir(&config);
            if cloud.is_some() {
                eprintln!("\nCloud-synced vault detected — using copy strategy.");
                eprintln!("Meetings will be copied to: {}", dest.display());
                eprintln!("This works with iCloud, Obsidian Sync, Dropbox, etc.");
            } else if tcc {
                eprintln!("\nTCC-protected path — using copy strategy.");
                eprintln!("Note: copy requires write access to the vault directory.");
                eprintln!("If this fails at runtime, use Minutes.app or grant FDA.");
            }
        }
        vault::VaultStrategy::Direct => {
            eprintln!("\nDirect mode: setting output_dir to vault meetings path.");
            eprintln!("All meetings will be written directly to the vault.");
            config.output_dir = vault_path.join(&config.vault.meetings_subdir);
        }
    }

    // Save config
    config.vault.enabled = true;
    config.vault.path = vault_path;
    config.vault.strategy = recommended.to_string();

    config
        .save()
        .map_err(|e| anyhow::anyhow!("failed to save config: {}", e))?;
    eprintln!(
        "\nVault configuration saved to: {}",
        Config::config_path().display()
    );
    eprintln!("Run `minutes vault status` to check health.");

    Ok(())
}

fn cmd_vault_status(config: &Config) -> Result<()> {
    use minutes_core::vault;

    let status = vault::check_health(config);
    match status {
        vault::VaultStatus::NotConfigured => {
            eprintln!("Vault: not configured");
            eprintln!("Run `minutes vault setup` to connect a vault.");
        }
        vault::VaultStatus::Healthy { strategy, path } => {
            eprintln!("Vault: healthy");
            eprintln!("  Strategy: {}", strategy);
            eprintln!("  Path: {}", path.display());
            eprintln!("  Subdir: {}", config.vault.meetings_subdir);
        }
        vault::VaultStatus::BrokenSymlink { link_path, target } => {
            eprintln!("Vault: BROKEN SYMLINK");
            eprintln!("  Link: {}", link_path.display());
            eprintln!("  Target: {} (does not exist)", target.display());
            eprintln!("Run `minutes vault setup` to fix.");
        }
        vault::VaultStatus::PermissionDenied { path } => {
            eprintln!("Vault: PERMISSION DENIED");
            eprintln!("  Path: {}", path.display());
            eprintln!("Grant Full Disk Access or use Minutes.app.");
        }
        vault::VaultStatus::MissingVaultDir { path } => {
            eprintln!("Vault: MISSING DIRECTORY");
            eprintln!("  Expected: {}", path.display());
            eprintln!("Run `minutes vault setup` to reconfigure.");
        }
    }
    Ok(())
}

fn cmd_vault_unlink(mut config: Config) -> Result<()> {
    if !config.vault.enabled {
        eprintln!("Vault is not configured.");
        return Ok(());
    }

    let old_path = config.vault.path.display().to_string();
    config.vault.enabled = false;
    config.vault.path = PathBuf::new();
    config.vault.strategy = "auto".into();

    config
        .save()
        .map_err(|e| anyhow::anyhow!("failed to save config: {}", e))?;
    eprintln!("Vault unlinked (was: {})", old_path);
    eprintln!("Note: any symlinks or copied files remain on disk.");
    Ok(())
}

fn cmd_vault_sync(config: &Config) -> Result<()> {
    use minutes_core::vault;

    if !config.vault.enabled {
        eprintln!("Vault is not configured. Run `minutes vault setup` first.");
        return Ok(());
    }

    eprintln!("Syncing meetings to vault...");
    match vault::sync_all(config) {
        Ok(synced) => {
            if synced.is_empty() {
                eprintln!("No files to sync (strategy may not require copying).");
            } else {
                eprintln!("Synced {} file(s) to vault.", synced.len());
                for path in &synced {
                    eprintln!("  {}", path.display());
                }
            }
        }
        Err(e) => {
            eprintln!("Sync failed: {}", e);
        }
    }
    Ok(())
}

// ──────────────────────────────────────────────────────────────
// minutes health — system readiness diagnostics
// ──────────────────────────────────────────────────────────────

fn cmd_health(json: bool) -> Result<()> {
    let config = Config::load();
    let items = minutes_core::health::check_all(&config);

    if json {
        let envelope = health_json_envelope(&config, &items)?;
        println!("{}", serde_json::to_string_pretty(&envelope)?);
    } else {
        let all_ready = items.iter().all(|i| i.state == "ready");
        for item in &items {
            let icon = match item.state.as_str() {
                "ready" => "\u{2713}", // ✓
                "attention" => "!",
                _ => "?",
            };
            let opt = if item.optional { " (optional)" } else { "" };
            eprintln!("  {} {}{}", icon, item.label, opt);
            eprintln!("    {}", item.detail);
        }
        if all_ready {
            eprintln!("\nAll systems ready.");
        } else {
            let attention_count = items.iter().filter(|i| i.state == "attention").count();
            eprintln!(
                "\n{} item{} need attention.",
                attention_count,
                if attention_count == 1 { "" } else { "s" }
            );
        }
    }

    Ok(())
}

fn health_json_envelope(
    config: &Config,
    items: &[minutes_core::health::HealthItem],
) -> Result<serde_json::Value> {
    let report = health_json_report(config, items);
    let mut envelope = serde_json::to_value(json_envelope("minutes health", report.clone()))?;
    let object = envelope
        .as_object_mut()
        .ok_or_else(|| anyhow::anyhow!("health JSON envelope must be an object"))?;
    for key in ["engine", "effective_engine", "reason"] {
        object.insert(key.to_string(), report[key].clone());
    }
    Ok(envelope)
}

fn health_json_report(
    config: &Config,
    items: &[minutes_core::health::HealthItem],
) -> serde_json::Value {
    let attention_count = items
        .iter()
        .filter(|item| item.state == "attention")
        .count();
    let resolution = minutes_core::transcribe::transcription_engine_resolution(config);
    let reported_model = if resolution.engine == "transcribe" {
        config.transcription.transcribe_model.as_str()
    } else {
        config.transcription.model.as_str()
    };
    serde_json::json!({
        "engine": config.transcription.engine,
        "effective_engine": resolution.engine,
        "reason": resolution.reason,
        "model": reported_model,
        "all_ready": attention_count == 0,
        "attention_count": attention_count,
        "items": items,
    })
}

// ──────────────────────────────────────────────────────────────
// minutes demo --full — Snow Crash themed sample meetings
// ──────────────────────────────────────────────────────────────

fn cmd_demo_full(config: &Config) -> Result<()> {
    let paths = demo_data::seed_demo_meetings(&config.output_dir)?;

    if paths.is_empty() {
        eprintln!("All demo meetings already exist. Run `minutes demo --clean --full` to re-seed.");
        return Ok(());
    }

    // Demo has a fixed cast of 6 characters
    demo_data::present_demo(paths.len(), 6, &config.output_dir);

    Ok(())
}

// minutes demo — deterministic pipeline demo with bundled audio
// ──────────────────────────────────────────────────────────────

/// Bundled short speech WAV used by `minutes demo`.
/// If this file doesn't exist at build time, compilation fails — intentionally.
const DEMO_WAV: &[u8] = include_bytes!("../assets/demo.wav");

fn cmd_demo(config: &Config) -> Result<()> {
    // Ensure output directory exists
    config.ensure_dirs()?;

    // Write bundled WAV to temp file
    let demo_dir = config.output_dir.join(".demo-temp");
    std::fs::create_dir_all(&demo_dir)?;
    let demo_path = demo_dir.join("demo.wav");
    std::fs::write(&demo_path, DEMO_WAV)?;

    eprintln!("Running demo pipeline...");
    let result = minutes_core::pipeline::process_with_progress(
        &demo_path,
        ContentType::Memo,
        Some("Minutes Demo"),
        config,
        |stage| {
            let label = match stage {
                minutes_core::pipeline::PipelineStage::Transcribing => "Transcribing demo audio",
                minutes_core::pipeline::PipelineStage::Diarizing => "Analyzing speakers",
                minutes_core::pipeline::PipelineStage::Summarizing => "Generating summary",
                minutes_core::pipeline::PipelineStage::Saving => "Saving demo",
            };
            eprintln!("  {}", label);
        },
    );

    // Clean up temp file
    std::fs::remove_file(&demo_path).ok();
    std::fs::remove_dir_all(&demo_dir).ok();

    match result {
        Ok(result) => {
            eprintln!("\nDemo complete! Saved: {}", result.path.display());
            let result_json = serde_json::json!({
                "status": "done",
                "file": result.path.display().to_string(),
                "title": result.title,
                "words": result.word_count,
            });
            println!("{}", serde_json::to_string_pretty(&result_json)?);
            Ok(())
        }
        Err(e) => {
            eprintln!("\nDemo failed: {}", e);
            eprintln!("Run `minutes health` to check the speech model and audio pipeline.");
            eprintln!(
                "If the speech model is missing, run `minutes setup`; otherwise please report the demo failure."
            );
            Err(e.into())
        }
    }
}

#[cfg(feature = "whisper")]
fn dictation_model_missing_message(
    event: &minutes_core::dictation::DictationEvent,
) -> Option<String> {
    let minutes_core::dictation::DictationEvent::ModelMissing {
        model,
        expected_path,
        setup_command,
    } = event
    else {
        return None;
    };
    Some(format!(
        "Dictation model not installed: {model}\nExpected: {expected_path}\nFix: {setup_command}"
    ))
}

fn cmd_dictate_preflight(_config: &Config) -> Result<()> {
    #[cfg(feature = "whisper")]
    {
        minutes_core::dictation::preflight_model(_config)
            .map_err(|event| anyhow::anyhow!(dictation_model_missing_message(&event).unwrap()))
    }

    #[cfg(not(feature = "whisper"))]
    Err(anyhow::anyhow!(
        "`minutes dictate` requires the `whisper` feature. Reinstall without `--no-default-features` to use local dictation."
    ))
}

#[cfg(feature = "whisper")]
fn cmd_dictate(stdout: bool, note_only: bool, config: &Config) -> Result<()> {
    use std::sync::atomic::AtomicBool;
    use std::sync::Arc;

    minutes_core::sensitive::ensure_inactive_for_recording()?;
    cmd_dictate_preflight(config)?;

    let permission_preflight = minutes_core::capture::preflight_microphone_only();
    if let Some(reason) = &permission_preflight.blocking_reason {
        anyhow::bail!("{}", reason);
    }
    for warning in &permission_preflight.warnings {
        eprintln!("[minutes] {}", warning);
    }

    eprintln!("[minutes] Starting dictation (Ctrl-C to stop)...");
    if config.dictation.accumulate {
        eprintln!(
            "[minutes] Speak naturally. Text accumulates across pauses and is written when dictation ends."
        );
    } else {
        eprintln!("[minutes] Speak naturally and pause to finish each utterance.");
    }

    let stop_flag = Arc::new(AtomicBool::new(false));
    let stop_clone = Arc::clone(&stop_flag);

    // Handle Ctrl-C (double press to force quit)
    ctrlc::set_handler(move || {
        if let InterruptAction::ForceExit(code) = handle_graceful_interrupt(
            &stop_clone,
            "Stopping dictation... (Ctrl+C again to force quit)",
        ) {
            // Skip C++ static teardown: the interrupted work may still hold a
            // live whisper context on another thread (#998).
            minutes_core::exit_without_cxx_teardown(code);
        }
    })?;

    // Ignore SIGTERM — `minutes stop` uses sentinel file for graceful shutdown
    #[cfg(unix)]
    unsafe {
        libc::signal(libc::SIGTERM, libc::SIG_IGN);
    }

    let mut config = config.clone();
    if stdout {
        config.dictation.destination = "stdout".into();
        config.dictation.daily_note_log = !note_only;
    } else if note_only {
        config.dictation.destination = "daily_note".into();
    } else if config.dictation.destination == "insert" {
        config.dictation.destination = "clipboard".into();
    }

    let outcome = minutes_core::dictation::run(
        stop_flag,
        &config,
        |event| {
            use minutes_core::dictation::DictationEvent;
            match event {
                DictationEvent::EngineReady { .. } => {}
                DictationEvent::Listening => eprintln!("[minutes] Listening..."),
                DictationEvent::Accumulating => eprintln!("[minutes] Speaking detected..."),
                DictationEvent::Processing => eprintln!("[minutes] Transcribing..."),
                DictationEvent::PartialText(text) => {
                    // Clear line and show partial text (streaming preview)
                    eprint!("\r\x1b[K[minutes] {}", text);
                }
                DictationEvent::StreamingPartial {
                    committed,
                    tentative,
                    ..
                } => {
                    eprint!("\r\x1b[K[minutes] {}{}", committed, tentative);
                }
                DictationEvent::AudioLevel(_) => {}
                DictationEvent::SilenceCountdown { .. } => {} // CLI doesn't show countdown
                DictationEvent::Success => {
                    eprintln!(); // newline after partial text
                    if config.dictation.accumulate {
                        eprintln!("[minutes] Captured text");
                    }
                }
                DictationEvent::Error => {
                    eprintln!(
                        "[minutes] Transcription failed (no recovery audio saved in CLI mode)"
                    )
                }
                event @ DictationEvent::ModelMissing { .. } => {
                    if let Some(message) = dictation_model_missing_message(&event) {
                        eprintln!("[minutes] {message}");
                    }
                }
                DictationEvent::Cancelled => eprintln!("[minutes] Dictation cancelled"),
                DictationEvent::Yielded => {
                    eprintln!("[minutes] Recording started — yielding dictation")
                }
            }
        },
        |result| {
            let stdout_result = (result.destination == "stdout").then(|| {
                // Flush each utterance so piped output is available immediately.
                use std::io::Write;
                let mut output = std::io::stdout().lock();
                writeln!(output, "{}", result.text).and_then(|()| output.flush())
            });
            let insertion = cli_dictation_delivery(&result, stdout_result);
            eprintln!("[minutes] {}", insertion.message);
            if let Some(ref path) = result.file_path {
                eprintln!("[minutes] Saved: {}", path.display());
            }
            let record = minutes_core::dictation_memory::DictationMemoryRecord::new(
                minutes_core::dictation_memory::DictationMemoryInput {
                    raw_text: result.raw_text.clone(),
                    cleaned_text: result.text.clone(),
                    pre_command_text: result.pre_command_text.clone(),
                    commands_applied: result.commands_applied.clone(),
                    duration_secs: result.duration_secs,
                    engine_id: result.engine_id.clone(),
                    engine_descriptor_version: result.engine_descriptor_version.clone(),
                    vocabulary_mode: None,
                    vocabulary_used: Vec::new(),
                    destination: result.destination.clone(),
                    insertion,
                    target_context: None,
                    file_path: result.file_path.clone(),
                    daily_note_appended: result.daily_note_appended,
                    recovery_audio_path: None,
                },
            );
            if config.dictation.history_policy != "off" {
                if let Err(error) = minutes_core::dictation_memory::append_record(record) {
                    eprintln!("[minutes] Could not update dictation history: {error}");
                }
            }
        },
    );

    // Hooks run on a background thread, which ends when this process exits.
    if !minutes_core::hooks::drain(std::time::Duration::ZERO) {
        eprintln!("[minutes] Waiting for the post_dictation hook to finish...");
        minutes_core::hooks::drain(minutes_core::hooks::HOOK_DEADLINE);
    }

    outcome?;
    Ok(())
}

#[cfg(feature = "whisper")]
fn cli_dictation_delivery(
    result: &minutes_core::dictation::DictationResult,
    stdout_result: Option<std::io::Result<()>>,
) -> minutes_core::dictation_memory::DictationInsertionMemory {
    let (method, status) = match result.destination.as_str() {
        "stdout" => (
            "stdout",
            stdout_result
                .unwrap_or_else(|| Err(std::io::Error::other("No output was written.")))
                .map(|()| ("printed", "Printed dictation to stdout."))
                .map_err(|error| format!("Could not write dictation to stdout: {error}")),
        ),
        "daily_note" if result.daily_note_appended => (
            "daily_note",
            Ok(("saved", "Saved dictation to the daily note.")),
        ),
        "daily_note" => (
            "daily_note",
            Err("Could not append dictation to the daily note.".into()),
        ),
        "clipboard" | "" => (
            "clipboard_only",
            match &result.clipboard_write {
                Some(Ok(())) => Ok(("copied", "Copied dictation to the clipboard.")),
                Some(Err(error)) => Err(format!(
                    "Could not copy dictation to the clipboard: {error}"
                )),
                None => Err("No dictation clipboard write was attempted.".into()),
            },
        ),
        _ if result.file_path.is_some() => ("file", Ok(("saved", "Saved dictation to a file."))),
        _ => ("file", Err("Could not save dictation to a file.".into())),
    };
    let (outcome, verified, message) = match status {
        Ok((outcome, message)) => (outcome, true, message.into()),
        Err(message) => ("failed", false, message),
    };
    minutes_core::dictation_memory::DictationInsertionMemory {
        outcome: outcome.into(),
        method: method.into(),
        verified,
        clipboard_restored: false,
        message,
    }
}

#[cfg(all(test, feature = "whisper"))]
#[test]
fn cli_dictation_history_records_the_actual_destination_outcome() {
    use minutes_core::dictation::DictationResult;

    let mut result = DictationResult {
        raw_text: "Fixture".into(),
        text: "Fixture".into(),
        pre_command_text: None,
        commands_applied: Vec::new(),
        text_mode: minutes_core::dictation_context::DictationTextMode::Unknown,
        duration_secs: 1.0,
        destination: "clipboard".into(),
        file_path: Some(PathBuf::from("saved.md")),
        daily_note_appended: false,
        clipboard_write: Some(Err("no wl-copy".into())),
        engine_id: "whisper".into(),
        engine_descriptor_version: None,
    };
    let failure = cli_dictation_delivery(&result, None);
    assert_eq!(failure.outcome, "failed");
    assert!(!failure.verified);
    assert!(failure.message.contains("no wl-copy"));

    result.clipboard_write = Some(Ok(()));
    let copied = cli_dictation_delivery(&result, None);
    assert_eq!(copied.outcome, "copied");
    assert!(copied.verified);

    result.destination = "stdout".into();
    let streamed = cli_dictation_delivery(&result, Some(Ok(())));
    assert_eq!(streamed.outcome, "printed");
    assert!(streamed.verified);

    result.destination = "daily_note".into();
    assert!(!cli_dictation_delivery(&result, None).verified);
    result.daily_note_appended = true;
    let saved = cli_dictation_delivery(&result, None);
    assert_eq!(saved.outcome, "saved");
    assert_eq!(saved.method, "daily_note");
}

#[cfg(not(feature = "whisper"))]
fn cmd_dictate(_stdout: bool, _note_only: bool, _config: &Config) -> Result<()> {
    Err(anyhow::anyhow!(
        "`minutes dictate` requires the `whisper` feature. Reinstall without `--no-default-features` to use local dictation."
    ))
}

/// Write the user's name into the config file the rest of Minutes reads.
///
/// Takes the path rather than resolving it so the behavior is testable without
/// mutating process-global environment.
fn persist_identity_name(name: &str, config_path: &Path) -> Result<()> {
    // `load_from` returns defaults for a missing file, which is what makes the
    // first enrollment on a fresh machine persist instead of silently doing
    // nothing, and it preserves unknown sections on the way back out.
    let mut saved = Config::load_from(config_path);
    saved.identity.name = Some(name.to_string());
    if let Some(parent) = config_path.parent() {
        std::fs::create_dir_all(parent)?;
    }
    saved.save_to(config_path)?;
    Ok(())
}

fn enrollment_embedding(result: &minutes_core::diarize::DiarizationResult) -> Result<&[f32]> {
    match (
        result.num_speakers,
        result.speaker_embeddings.len(),
        result.speaker_embeddings.values().next(),
    ) {
        (1, 1, Some(embedding)) => Ok(embedding.as_slice()),
        _ => anyhow::bail!(
            "Could not isolate one consistent speaker for enrollment. No profile was changed. \
             Record a clear sample with only you speaking, then try again. \
             For help: https://github.com/silverstein/minutes/discussions"
        ),
    }
}

fn cmd_enroll(file: Option<&Path>, duration: u64, config: &Config) -> Result<()> {
    use minutes_core::voice;

    if !assistant_policy_allows_restricted_content() {
        anyhow::bail!("voice enrollment is unavailable under the active assistant policy");
    }

    // Step 1: Check name — offer to set it if missing
    let my_name = match config.identity.name.as_ref() {
        Some(name) if !name.is_empty() => name.clone(),
        _ => {
            eprintln!(
                "Your name isn't set yet. This is needed so Minutes knows which speaker is you."
            );
            eprint!("What's your name? ");
            let mut input = String::new();
            std::io::stdin().read_line(&mut input)?;
            let name = input.trim().to_string();
            if name.is_empty() {
                return Err(anyhow::anyhow!("Name is required for voice enrollment."));
            }
            // Save through the same path and writer the rest of Minutes uses.
            //
            // This previously resolved the file with `dirs::config_dir()`, which
            // is `~/Library/Application Support` on macOS while `Config` reads
            // `~/.config`, so the name was written where nothing would read it.
            // It also ignored `MINUTES_CONFIG_PATH`.
            //
            // It also only wrote when the file already existed, so on a machine
            // with no config yet the name was silently dropped after being
            // typed, and the next run asked again.
            //
            // And it edited the file as text, replacing the first `[identity]`
            // it found anywhere, including inside a comment or a string value.
            // Reloading and saving keeps unknown sections intact without
            // guessing at the document's shape.
            let config_path = Config::config_path();
            persist_identity_name(&name, &config_path)?;
            eprintln!("Saved your name to {}", config_path.display());
            name
        }
    };

    // Step 2: Check diarization models
    if !minutes_core::diarize::models_installed(config) {
        eprintln!("Speaker diarization models aren't installed yet.");
        eprintln!("Run this first:  minutes setup --diarization");
        eprintln!("Then try:        minutes enroll");
        return Err(anyhow::anyhow!(
            "Diarization models required for voice enrollment."
        ));
    }

    // Step 3: Record or load audio
    eprintln!();
    eprintln!(
        "  \x1b[1;36m◉ Voice Enrollment\x1b[0m  \x1b[2mfor\x1b[0m \x1b[1m{}\x1b[0m",
        my_name
    );
    eprintln!();

    // Keep the exact temporary file capability through enrollment. Error
    // paths preserve it: a timed-out capture writer may still be retiring.
    let mut captured_clip = None;
    let audio_path = if let Some(path) = file {
        if !path.exists() {
            return Err(anyhow::anyhow!("File not found: {}", path.display()));
        }
        eprintln!("  Using audio file: {}", path.display());
        path.to_path_buf()
    } else {
        eprintln!("  This creates a voice profile so Minutes can identify you");
        eprintln!(
            "  in future meetings. Just talk normally for {} seconds.",
            duration
        );
        eprintln!();
        eprintln!("  Tips:");
        eprintln!("  - Use the same mic you use for meetings");
        eprintln!("  - Talk at your normal volume and pace");
        eprintln!("  - Say anything — read something aloud, describe your day");
        eprintln!();
        eprint!("  Ready? Press Enter to start recording...");
        let mut buf = String::new();
        std::io::stdin().read_line(&mut buf)?;

        eprintln!();
        eprintln!(
            "  \x1b[1;32m● REC\x1b[0m  \x1b[1mSpeak now!\x1b[0m  ({}s)",
            duration
        );
        eprintln!();

        let tmp_dir = std::env::temp_dir()
            .canonicalize()?
            .join(format!("minutes-enroll-{}", std::process::id()));
        let directory =
            minutes_core::policy_fs::BoundRecoveryDirectory::prepare_owner_private(&tmp_dir)?;
        let reservation = directory.create_random_private_control_file("enroll", &[])?;
        let mut wav_name = reservation
            .display_path()
            .file_name()
            .context("enrollment reservation has no filename")?
            .to_os_string();
        wav_name.push(".wav");
        let reservation = directory.rename_bound_no_replace(reservation, &wav_name)?;
        let tmp_path = reservation.display_path().to_path_buf();
        captured_clip = Some((directory, reservation));
        let stop_flag = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
        let flag_clone = stop_flag.clone();
        std::thread::spawn(move || {
            std::thread::sleep(std::time::Duration::from_millis(duration * 1000));
            flag_clone.store(true, std::sync::atomic::Ordering::Relaxed);
        });
        minutes_core::capture::record_to_wav(&tmp_path, stop_flag, config).with_context(|| {
            format!(
                "Enrollment capture failed; its private sample is retained at {}",
                tmp_path.display()
            )
        })?;
        eprintln!("  \x1b[1;32m✓\x1b[0m Recording captured.");
        tmp_path
    };

    // Step 4: Extract voice embedding
    eprintln!("  \x1b[2mAnalyzing your voice...\x1b[0m");
    let result = minutes_core::diarize::diarize(&audio_path, config)
        .ok_or_else(|| anyhow::anyhow!(
            "Could not analyze the recording. Make sure you spoke clearly and your mic is working.\n\
             Check with: minutes devices"
        ))?;

    if result.segments.is_empty() {
        return Err(anyhow::anyhow!(
            "No speech detected in the recording.\n\n\
             Try again:\n\
             - Make sure your mic is not muted\n\
             - Speak at normal volume\n\
             - Reduce background noise\n\
             - Check your mic: minutes devices"
        ));
    }

    eprintln!("  \x1b[2mComputing voice profile...\x1b[0m");

    // Refuse ambiguity before opening the profile database. A warning cannot
    // make an arbitrary HashMap entry a safe identity for the user's voice.
    let embedding = enrollment_embedding(&result)?.to_vec();

    // Step 5: Save
    let conn = voice::open_db().map_err(|e| anyhow::anyhow!("{}", e))?;
    let slug: String = my_name
        .to_lowercase()
        .chars()
        .map(|c: char| if c.is_alphanumeric() { c } else { '-' })
        .collect::<String>()
        .trim_matches('-')
        .to_string();
    voice::save_profile_blended(
        &conn,
        &slug,
        &my_name,
        &embedding,
        "self-enrollment",
        voice::model_version(config),
    )
    .map_err(|e| anyhow::anyhow!("{}", e))?;

    let profiles = voice::list_profiles(&conn).map_err(|e| anyhow::anyhow!("{}", e))?;
    if let Some(p) = profiles.iter().find(|p| p.person_slug == slug) {
        eprintln!();
        eprintln!("  \x1b[1;32m✓ Voice profile saved!\x1b[0m");
        eprintln!("  \x1b[2m───────────────────────\x1b[0m");
        eprintln!("  \x1b[2mName:\x1b[0m     \x1b[1m{}\x1b[0m", p.name);
        eprintln!("  \x1b[2mSamples:\x1b[0m  {}", p.sample_count);
        eprintln!("  \x1b[2mModel:\x1b[0m    {}", p.model_version);
        eprintln!();
        eprintln!("  \x1b[36mWhat happens next:\x1b[0m");
        eprintln!("  \x1b[2m›\x1b[0m Your voice will be auto-identified in future meetings");
        eprintln!(
            "  \x1b[2m›\x1b[0m Your lines show as \x1b[1m[{}]\x1b[0m instead of [SPEAKER_X]",
            p.name
        );
        eprintln!("  \x1b[2m›\x1b[0m Run \x1b[33mminutes enroll\x1b[0m again to improve accuracy");
        eprintln!("  \x1b[2m›\x1b[0m Run \x1b[33mminutes voices\x1b[0m to see your profile");
    }

    if let Some((directory, sample)) = captured_clip {
        if let Err(error) = directory.remove_owned_private_file(sample) {
            tracing::warn!(%error, path = %audio_path.display(), "enrollment succeeded but private sample cleanup failed");
        }
    }
    Ok(())
}

fn cmd_voices(delete: bool, json: bool) -> Result<()> {
    use minutes_core::voice;
    if delete && !assistant_policy_allows_restricted_content() {
        anyhow::bail!("voice deletion is unavailable under the active assistant policy");
    }
    let conn = voice::open_db().map_err(|e| anyhow::anyhow!("{}", e))?;
    voice::migrate_legacy_profiles(&conn).map_err(|e| anyhow::anyhow!("{}", e))?;
    if delete {
        let profiles =
            voice::list_profiles_for_display(&conn).map_err(|e| anyhow::anyhow!("{}", e))?;
        if profiles.is_empty() {
            eprintln!("No voice profiles enrolled.");
            return Ok(());
        }
        for p in &profiles {
            voice::delete_profile(&conn, &p.person_slug).map_err(|e| anyhow::anyhow!("{}", e))?;
            eprintln!("Deleted voice profile: {}", p.name);
        }
        return Ok(());
    }
    let profiles = voice::list_profiles_for_display(&conn).map_err(|e| anyhow::anyhow!("{}", e))?;
    if json {
        println!("{}", serde_json::to_string_pretty(&profiles)?);
        return Ok(());
    }
    if profiles.is_empty() {
        eprintln!("No voice profiles enrolled.\nRun: minutes enroll");
        return Ok(());
    }
    eprintln!("Voice profiles:");
    for p in &profiles {
        eprintln!(
            "  {} — {} samples, {} ({})",
            p.name, p.sample_count, p.source, p.model_version
        );
        eprintln!(
            "    enrolled: {}, updated: {}",
            p.enrolled_at.get(..10).unwrap_or(&p.enrolled_at),
            p.updated_at.get(..10).unwrap_or(&p.updated_at)
        );
    }
    Ok(())
}

fn cmd_confirm(
    meeting_path: &Path,
    speaker: Option<&str>,
    name: Option<&str>,
    save_voice: bool,
    config: &Config,
) -> Result<()> {
    use minutes_core::diarize::{AttributionSource, Confidence};
    use minutes_core::overlays;

    if !assistant_policy_allows_restricted_content() {
        anyhow::bail!("speaker confirmation is unavailable under the active assistant policy");
    }
    if save_voice {
        anyhow::bail!(
            "--save-voice cannot trust legacy meeting embedding sidecars; omit it and use provenance-bound voice enrollment"
        );
    }

    let authorized = read_direct_meeting(meeting_path, config)?;
    let meeting_path = &authorized.path;
    let mut frontmatter = authorized.frontmatter.clone();

    if frontmatter.speaker_map.is_empty() {
        eprintln!("No speaker attributions found in this meeting.");
        eprintln!("Process the meeting with diarization enabled first.");
        return Ok(());
    }

    let mut overlay_writes: Vec<(String, String, String)> = Vec::new();

    // Non-interactive mode: confirm a specific speaker
    if let (Some(speaker_label), Some(new_name)) = (speaker, name) {
        let found = frontmatter
            .speaker_map
            .iter_mut()
            .find(|a| a.speaker_label == speaker_label);

        if let Some(attr) = found {
            let old_confidence = attr.confidence;
            let old_name = attr.name.clone();
            attr.name = new_name.to_string();
            attr.confidence = Confidence::High;
            attr.source = AttributionSource::Manual;
            overlay_writes.push((speaker_label.to_string(), new_name.to_string(), old_name));
            reauthorize_direct_meeting_exact(&authorized, config)?;
            eprintln!(
                "Confirmed: {} = {} (was {:?} → High)",
                speaker_label, new_name, old_confidence
            );
        } else {
            return Err(anyhow::anyhow!(
                "Speaker '{}' not found in speaker_map. Available: {}",
                speaker_label,
                frontmatter
                    .speaker_map
                    .iter()
                    .map(|a| a.speaker_label.as_str())
                    .collect::<Vec<_>>()
                    .join(", ")
            ));
        }
    } else {
        // Interactive mode: walk through all attributions
        reauthorize_direct_meeting_exact(&authorized, config)?;
        eprintln!("Speaker attributions for: {}", frontmatter.title);
        eprintln!();

        for attr in &mut frontmatter.speaker_map {
            reauthorize_direct_meeting_exact(&authorized, config)?;
            if attr.confidence == Confidence::High {
                eprintln!(
                    "  {} = {} (high, {:?}) ✓",
                    attr.speaker_label, attr.name, attr.source
                );
                continue;
            }

            eprint!(
                "  {} = {} ({:?}, {:?}) — confirm? [Y/n/name]: ",
                attr.speaker_label, attr.name, attr.confidence, attr.source
            );

            let mut input = String::new();
            std::io::stdin().read_line(&mut input)?;
            let input = input.trim();
            reauthorize_direct_meeting_exact(&authorized, config)?;

            if input.is_empty()
                || input.eq_ignore_ascii_case("y")
                || input.eq_ignore_ascii_case("yes")
            {
                let old_name = attr.name.clone();
                attr.confidence = Confidence::High;
                attr.source = AttributionSource::Manual;
                overlay_writes.push((attr.speaker_label.clone(), attr.name.clone(), old_name));
                eprintln!("    → Confirmed: {} = {}", attr.speaker_label, attr.name);
            } else if input.eq_ignore_ascii_case("n") || input.eq_ignore_ascii_case("no") {
                eprintln!("    → Skipped");
            } else {
                // User typed a different name
                let old_name = attr.name.clone();
                attr.name = input.to_string();
                attr.confidence = Confidence::High;
                attr.source = AttributionSource::Manual;
                overlay_writes.push((attr.speaker_label.clone(), attr.name.clone(), old_name));
                eprintln!("    → Updated: {} = {}", attr.speaker_label, attr.name);
            }
        }
    }

    if !overlay_writes.is_empty() {
        reauthorize_direct_meeting_exact(&authorized, config)?;
    }
    for (speaker_label, confirmed_name, previous_name) in &overlay_writes {
        overlays::write_speaker_confirmation(
            meeting_path,
            speaker_label,
            confirmed_name,
            Some(previous_name),
            Some("minutes confirm"),
        )
        .map_err(|e| anyhow::anyhow!("{}", e))?;
    }

    let confirmed_count = frontmatter
        .speaker_map
        .iter()
        .filter(|a| a.confidence == Confidence::High)
        .count();
    reauthorize_direct_meeting_exact(&authorized, config)?;
    eprintln!(
        "\nSpeaker overlay updated: {}/{} speakers confirmed. Meeting markdown was not rewritten.",
        confirmed_count,
        frontmatter.speaker_map.len()
    );

    Ok(())
}

#[cfg(feature = "whisper")]
fn cmd_live(config: &Config) -> Result<()> {
    use std::sync::atomic::AtomicBool;
    use std::sync::Arc;

    minutes_core::sensitive::ensure_inactive_for_recording()?;
    let permission_preflight = minutes_core::capture::preflight_microphone_only();
    if let Some(reason) = &permission_preflight.blocking_reason {
        anyhow::bail!("{}", reason);
    }
    for warning in &permission_preflight.warnings {
        eprintln!("[minutes] {}", warning);
    }

    let status = program_status::ProgramStatus::from_config(config);
    eprintln!("Starting live transcript session...");
    eprintln!("Press Ctrl-C or run `minutes stop` to end.\n");

    let stop = Arc::new(AtomicBool::new(false));
    let stop_clone = Arc::clone(&stop);

    // Handle Ctrl-C (double press to force quit)
    ctrlc::set_handler(move || {
        if let InterruptAction::ForceExit(code) = handle_graceful_interrupt(
            &stop_clone,
            "Stopping gracefully... (Ctrl+C again to force quit)",
        ) {
            // Skip C++ static teardown: the interrupted work may still hold a
            // live whisper context on another thread (#998).
            minutes_core::exit_without_cxx_teardown(code);
        }
    })
    .ok();

    // Ignore SIGTERM — `minutes stop` uses sentinel file for graceful shutdown
    #[cfg(unix)]
    unsafe {
        libc::signal(libc::SIGTERM, libc::SIG_IGN);
    }

    // No sentinel watcher needed — run_inner already polls check_and_clear_sentinel
    // directly in its main loop, avoiding the thread-join and double-consume race.
    let live_context_session_id =
        minutes_core::desktop_context::maybe_start_live_transcript_session(
            &config.desktop_context,
            Local::now(),
        );
    let _desktop_context_collector = live_context_session_id.as_ref().and_then(|session_id| {
        match minutes_core::desktop_context::DesktopContextCollector::start(
            session_id.clone(),
            minutes_core::desktop_context::DesktopContextSessionKind::LiveTranscript,
            config.desktop_context.clone(),
        ) {
            Ok(collector) => Some(collector),
            Err(error) => {
                tracing::warn!(error = %error, "desktop context collector unavailable for CLI live transcript");
                None
            }
        }
    });

    let relay_epoch = chrono::Utc::now().timestamp_millis().unsigned_abs().max(1);
    let (partial_publisher, partial_subscriber) = minutes_core::live_partials::channel_with_source(
        relay_epoch,
        minutes_core::live_partials::DEFAULT_PARTIAL_CHANNEL_CAPACITY,
        "standalone",
    );
    let capture_relay = match minutes_core::copilot::CaptureRelayServer::start(
        minutes_core::copilot::CopilotEvidenceMode::CaptureRelayPartials,
        Some(partial_subscriber),
    ) {
        Ok(relay) => Some(relay),
        Err(minutes_core::copilot::CaptureRelayError::AlreadyOwned(owner_pid)) => {
            anyhow::bail!(
                "Another Minutes process (PID {owner_pid}) already owns capture. Live Transcript did not open a second microphone; use `minutes transcript` to follow the existing session."
            );
        }
        Err(minutes_core::copilot::CaptureRelayError::OwnershipBusy) => {
            anyhow::bail!(
                "Another Minutes process is starting or stopping capture. Live Transcript did not open a second microphone; wait a moment and try again."
            );
        }
        Err(error) => {
            eprintln!(
                "[minutes] Live coaching cannot attach to this transcript: {error}. Live transcription continues, but Minutes will not open a second microphone for coaching."
            );
            None
        }
    };

    // Hand capture ownership back as soon as listening stops, not after the
    // meeting pipeline: a desktop recording started right after Live stops
    // (Go Live switching to both-sides call capture) would otherwise be
    // refused as "already owns capture" for the whole processing time (#1110).
    let live_ticker = status.start_elapsed("Live transcript");
    let release_status = status.clone();
    match minutes_core::live_transcript::run_with_partials_releasing_capture(
        stop,
        config,
        live_context_session_id,
        Some(partial_publisher),
        Box::new(move || {
            drop(capture_relay);
            live_ticker.stop();
            release_status.report(
                program_status::State::Working,
                None,
                "Finishing live transcript",
            );
        }),
    ) {
        Ok((lines, duration, path)) => {
            status.report(program_status::State::Done, None, "Live transcript saved");
            eprintln!("\nLive transcript complete:");
            eprintln!("  {} utterances in {:.0}s", lines, duration);
            eprintln!("  Saved to: {}", path.display());
            Ok(())
        }
        Err(e) => {
            status.report(program_status::State::Error, None, "Live transcript failed");
            eprintln!("Live transcript error: {}", e);
            Err(e.into())
        }
    }
}

#[cfg(not(feature = "whisper"))]
fn cmd_live(_config: &Config) -> Result<()> {
    Err(anyhow::anyhow!(
        "`minutes live` requires the `whisper` feature. Reinstall without `--no-default-features` to use live transcription."
    ))
}

#[cfg(feature = "whisper")]
#[derive(Serialize)]
struct TranscriptCaptureRelayProjection {
    session_id: String,
    owner_pid: u32,
    evidence_mode: minutes_core::copilot::CopilotEvidenceMode,
    cursor: minutes_core::copilot::RelayCursor,
}

#[cfg(feature = "whisper")]
#[derive(Serialize)]
struct LiveEvidenceSnapshotV1 {
    schema_version: u32,
    active: bool,
    finals: Vec<minutes_core::live_transcript::TranscriptLine>,
    current_draft: Option<minutes_core::copilot::RelayCurrentDraft>,
    draft_state: minutes_core::copilot::RelayDraftState,
    capture_relay: Option<TranscriptCaptureRelayProjection>,
    transcript_status: minutes_core::live_transcript::SessionStatus,
    #[serde(skip_serializing_if = "Option::is_none")]
    capture_relay_error: Option<String>,
    gap: bool,
}

#[cfg(feature = "whisper")]
fn relay_draft_state_label(state: minutes_core::copilot::RelayDraftState) -> &'static str {
    use minutes_core::copilot::RelayDraftState;
    match state {
        RelayDraftState::Current => "current",
        RelayDraftState::None => "no speech in progress",
        RelayDraftState::Finalizing => "speech ended; finalizing",
        RelayDraftState::Superseded => "superseded",
        RelayDraftState::Stale => "stale; ignored",
        RelayDraftState::Unavailable => "unavailable",
        RelayDraftState::Unsupported => "finalized transcript only",
    }
}

/// The bracketed line printed after the finals when there is no provisional
/// draft. `None` means nothing worth printing.
#[cfg(feature = "whisper")]
fn current_speech_summary_line(
    active: bool,
    draft_state: minutes_core::copilot::RelayDraftState,
    disabled: Option<minutes_core::live_transcript::LiveTranscriptDisabled>,
) -> Option<String> {
    if disabled.is_some() {
        return Some(
            "[live transcript off for this recording: live_transcript.recording_sidecar = false; the transcript is written after stop]"
                .to_string(),
        );
    }
    (active && draft_state != minutes_core::copilot::RelayDraftState::None)
        .then(|| format!("[current speech: {}]", relay_draft_state_label(draft_state)))
}

#[cfg(feature = "whisper")]
fn read_current_speech_replay() -> std::result::Result<
    (
        TranscriptCaptureRelayProjection,
        minutes_core::copilot::RelayDraftSnapshot,
    ),
    minutes_core::copilot::CaptureRelayError,
> {
    use minutes_core::copilot::{reduce_relay_draft, CaptureRelayClient, RelayCursor, RelayFrame};
    use std::time::Instant;

    let mut client = CaptureRelayClient::connect(RelayCursor::default())?;
    let discovery = client.discovery().clone();
    let deadline = Instant::now() + Duration::from_millis(350);
    let mut quiet_since = Instant::now();
    let mut frames = Vec::<RelayFrame>::new();
    loop {
        match client.try_recv()? {
            Some(frame) => {
                frames.push(frame);
                quiet_since = Instant::now();
            }
            None if !frames.is_empty() && quiet_since.elapsed() >= Duration::from_millis(40) => {
                break;
            }
            None if Instant::now() >= deadline => break,
            None => std::thread::sleep(Duration::from_millis(5)),
        }
    }
    let cursor = client.cursor();
    let snapshot = reduce_relay_draft(&frames, discovery.evidence_mode, chrono::Utc::now());
    Ok((
        TranscriptCaptureRelayProjection {
            session_id: discovery.session_id,
            owner_pid: discovery.owner_pid,
            evidence_mode: discovery.evidence_mode,
            cursor,
        },
        snapshot,
    ))
}

#[derive(clap::Args)]
#[command(args_conflicts_with_subcommands = true)]
struct RoomCliArgs {
    /// Workspace host: auto (Rex/herdr when running inside one, else plain), plain (current terminal), rex, or herdr
    #[arg(long, default_value = "auto", value_parser = ["auto", "plain", "rex", "herdr"])]
    host: String,

    /// Workflow mode focus: prep (pre-call brief), live (active call), or debrief (post-call synthesis)
    #[arg(long, default_value = "live", value_parser = ["prep", "live", "debrief"])]
    mode: String,

    /// Launch inside an OS-enforced Scoped Room (read-only capability-exported evidence, dedicated writable/, no ambient $HOME or ~/.minutes; fails closed if isolation is unavailable)
    #[arg(long, conflicts_with_all = ["cwd", "print_resume_rule"])]
    scoped: bool,

    /// Allow outbound IP network access inside a `--scoped` room (local Unix control sockets remain blocked)
    #[arg(long, requires = "scoped")]
    allow_network: bool,

    /// Extra read-only directory to expose inside a `--scoped` room (repeatable; rejects ~/.minutes, meetings dir, $HOME, and /)
    #[arg(long, requires = "scoped")]
    allow_read: Vec<PathBuf>,

    /// Host environment variable to pass into a `--scoped` room, by name only (repeatable; rejects SSH_AUTH_SOCK, REX_*, HERDR_* and variables the room sets itself)
    #[arg(long, value_name = "NAME", requires = "scoped")]
    allow_env: Vec<String>,

    /// Limit exported `--scoped` evidence to meetings involving this person/slug
    #[arg(long, requires = "scoped")]
    scope_person: Option<String>,

    /// Limit exported `--scoped` evidence to meetings whose title or filename matches this filter
    #[arg(long, requires = "scoped")]
    scope_meeting: Option<String>,

    /// Maximum authorized meetings to export into a `--scoped` room (default 50, max 200)
    #[arg(long, default_value_t = 50, requires = "scoped")]
    max_meetings: usize,

    /// Print the generated OS sandbox profile/command for a `--scoped` room and exit
    #[arg(long, requires = "scoped")]
    print_profile: bool,

    /// Keep the ephemeral `--scoped` room directory on disk after `--dry-run` or `--print-profile`
    #[arg(long, requires = "scoped")]
    keep_room: bool,

    /// Target Rex session ID or label (defaults to $REX_SESSION, or creates a new session)
    #[arg(long)]
    rex_session: Option<String>,

    /// Window/tab label for the room
    #[arg(long, default_value = "meeting")]
    label: String,

    /// Agent command to launch in the workspace, e.g. "codex" or "claude --model sonnet" (defaults to [assistant] agent in config.toml)
    #[arg(long)]
    agent: Option<String>,

    /// Prepare the workspace (and transcript pane on Rex/herdr) without launching an agent
    #[arg(long)]
    no_agent: bool,

    /// Also open a live meeting doc watch pane (`minutes doc watch`) in the room
    #[arg(long)]
    doc: bool,

    /// Capture session ID to pass to `minutes doc watch` when `--doc` is enabled
    #[arg(long)]
    doc_session: Option<String>,

    /// Seed the live meeting doc with cited local-memory prep cards (`minutes doc prep`)
    #[arg(long)]
    prep: bool,

    /// Seed local-memory prep cards filtered by topic (implies `--prep`)
    #[arg(long)]
    prep_topic: Option<String>,

    /// Seed local-memory prep cards filtered by person/assignee (implies `--prep`)
    #[arg(long)]
    prep_person: Option<String>,

    /// Working directory for the agent (defaults to the Minutes harness workspace; a custom directory is never modified)
    #[arg(long)]
    cwd: Option<PathBuf>,

    /// Prepare the harness workspace, print its path, and exit (e.g. `cd "$(minutes room --print-path)"`)
    #[arg(long, conflicts_with_all = ["cwd", "print_resume_rule"])]
    print_path: bool,

    /// Print the optional Rex init.lua trust rule for OSC 7577 transcript-pane resume and exit
    #[arg(long)]
    print_resume_rule: bool,

    /// Print the room layout commands without opening panes
    #[arg(long)]
    dry_run: bool,

    /// Output structured JSON
    #[arg(long)]
    json: bool,

    #[command(subcommand)]
    action: Option<RoomCliAction>,
}

#[derive(clap::Subcommand, Debug, PartialEq, Eq)]
enum RoomCliAction {
    /// Review harness-proposed speaker corrections (`live/corrections/<id>.yaml`) for the active session
    Corrections {
        #[command(subcommand)]
        action: room::CorrectionsAction,
    },
    /// List preserved or stale Scoped Rooms under `~/.minutes/scoped-rooms/`
    List {
        /// Age threshold in hours before a room is marked stale
        #[arg(long, default_value_t = minutes_core::scoped_room::DEFAULT_SCOPED_ROOM_TTL_HOURS)]
        ttl_hours: u64,
        /// Emit machine-readable JSON
        #[arg(long)]
        json: bool,
    },
    /// Prune expired Scoped Rooms older than `--ttl-hours`
    Prune {
        /// Age threshold in hours before a room is eligible for removal
        #[arg(long, default_value_t = minutes_core::scoped_room::DEFAULT_SCOPED_ROOM_TTL_HOURS)]
        ttl_hours: u64,
        /// Show which rooms would be removed without deleting them
        #[arg(long)]
        dry_run: bool,
        /// Emit machine-readable JSON
        #[arg(long)]
        json: bool,
    },
}

#[derive(clap::Args, Debug)]
struct ClipCliArgs {
    /// Override the meetings directory used when resolving meeting slugs or paths
    #[arg(long)]
    dir: Option<PathBuf>,

    /// Meeting slug, meeting Markdown path, or WAV file path
    target: String,

    /// Time range START-END: `01:25-01:45`, `00:01:25-00:01:45`, or seconds like `85-105`
    #[arg(required_unless_present_any = ["start", "doubt"])]
    range: Option<String>,

    /// Range start (instead of START-END)
    #[arg(long, conflicts_with_all = ["range", "doubt"], requires = "end")]
    start: Option<String>,

    /// Range end (instead of START-END)
    #[arg(long, conflicts_with_all = ["range", "doubt"], requires = "start")]
    end: Option<String>,

    /// Scan target for high-stakes acoustically doubted spans and suggest (or cut) surgical verification clips
    #[arg(long, conflicts_with_all = ["range", "start", "end"])]
    doubt: bool,

    /// Maximum doubted spans to return/cut (only with --doubt)
    #[arg(long, default_value_t = 8, requires = "doubt")]
    max: usize,

    /// Cut surgical WAV clips for each doubted span (only with --doubt)
    #[arg(long, requires = "doubt")]
    cut: bool,

    /// Include all acoustically doubted spans, not only high-stakes turns (only with --doubt)
    #[arg(long, requires = "doubt")]
    all_acoustic: bool,

    /// Output WAV path (or directory when used with `--doubt --cut`). Never overwritten.
    #[arg(long)]
    out: Option<PathBuf>,

    /// Output structured JSON
    #[arg(long)]
    json: bool,
}

fn format_doubt_report_text(report: &minutes_core::acoustic_doubt::DoubtReport) -> String {
    if let Some(note) = &report.not_analyzed {
        return note.clone();
    }
    if report.spans.is_empty() {
        return format!(
            "No high-stakes acoustic doubts found across {} segment(s).",
            report.total_segments_scanned
        );
    }
    let mut lines = Vec::new();
    let ratio = report
        .estimated_clip_ratio_pct
        .map(|p| format!(" (~{p:.1}% of audio)"))
        .unwrap_or_default();
    lines.push(format!(
        "Acoustic doubts: {} of {} scanned segment(s){ratio}",
        report.spans.len(),
        report.total_segments_scanned
    ));
    if !report.audio_available {
        lines.push(
            "  Note: raw WAV audio is no longer on disk; transcript-only doubt signals shown."
                .into(),
        );
    }
    for span in &report.spans {
        let spk = span
            .speaker
            .as_deref()
            .map(|s| format!("[{s}] "))
            .unwrap_or_default();
        let terms = if span.suspect_terms.is_empty() {
            String::new()
        } else {
            format!(" | terms: {}", span.suspect_terms.join(", "))
        };
        lines.push(format!(
            "  {} ({}, score {:.2}) {spk}{}{terms}",
            span.id, span.clip_range_str, span.score, span.text
        ));
        if let Some(wav) = &span.clipped_wav {
            lines.push(format!("    clip: {}", wav.display()));
        } else if report.audio_available {
            lines.push(format!("    verify: {}", span.clip_command));
        }
    }
    lines.join("\n")
}

/// `minutes clip`: slice a WAV clip, or scan for high-stakes acoustic doubts
/// (`--doubt`). Restricted meetings are refused and pruned raw audio is
/// reported honestly (see `minutes_core::clip` and `minutes_core::acoustic_doubt`).
fn cmd_clip(args: ClipCliArgs, config: &Config) -> Result<()> {
    use minutes_core::{acoustic_doubt, clip};
    if args.doubt {
        let options = acoustic_doubt::DoubtOptions {
            max_spans: args.max,
            all_acoustic: args.all_acoustic,
            cut_clips: args.cut,
            out_dir: args.out,
            ..Default::default()
        };
        let report = acoustic_doubt::analyze_target(&args.target, config, &options)?;
        if args.json {
            println!("{}", serde_json::to_string_pretty(&report)?);
            return Ok(());
        }
        println!("{}", format_doubt_report_text(&report));
        return Ok(());
    }

    let range = clip::ClipRange::from_parts(
        args.range.as_deref(),
        args.start.as_deref(),
        args.end.as_deref(),
    )?;
    let report = clip::clip(&args.target, range, args.out.as_deref(), config)?;
    if args.json {
        println!("{}", serde_json::to_string_pretty(&report)?);
        return Ok(());
    }
    println!("{}", report.output.display());
    eprintln!(
        "Clipped {}-{} ({:.1} s) from {}",
        clip::format_ms(report.start_ms),
        clip::format_ms(report.end_ms),
        report.duration_ms as f64 / 1000.0,
        report.source.display()
    );
    if report.clamped {
        eprintln!(
            "  Requested end {} ran past the audio; clipped to its end.",
            clip::format_ms(report.requested.end_ms)
        );
    }
    Ok(())
}

#[cfg(feature = "whisper")]
fn cmd_transcript(
    since: Option<&str>,
    status: bool,
    follow: bool,
    format: Option<&str>,
    include_current: bool,
) -> Result<()> {
    let format = transcript_follow::effective_transcript_format(format, follow);

    if follow {
        if status {
            anyhow::bail!("--follow cannot be used with --status");
        }
        if include_current {
            anyhow::bail!("--follow cannot be used with --include-current");
        }
        let initial = transcript_follow::parse_since_window(since)?;
        let follow_format = match format {
            "json" => transcript_follow::FollowFormat::Json,
            _ => transcript_follow::FollowFormat::Text,
        };
        let stop = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
        let stop_clone = std::sync::Arc::clone(&stop);
        let _ = ctrlc::set_handler(move || {
            stop_clone.store(true, std::sync::atomic::Ordering::Relaxed);
        });
        // OSC 7577 resume safety: terminal restarts deliver SIGHUP/SIGTERM and
        // expect the process to die *without* emitting `clear=1` (otherwise the
        // restart wipes the resume record it is trying to restore). Only user
        // Ctrl-C (SIGINT) should exit cleanly and drop ResumeGuard. Restoring
        // SIG_DFL here keeps that invariant even if `ctrlc/termination` is ever
        // enabled in the workspace.
        #[cfg(unix)]
        unsafe {
            libc::signal(libc::SIGHUP, libc::SIG_DFL);
            libc::signal(libc::SIGTERM, libc::SIG_DFL);
        }
        let options = transcript_follow::FollowOptions::for_cli(follow_format, initial);
        let resume_argv: &[&str] = match follow_format {
            transcript_follow::FollowFormat::Json => {
                &["minutes", "transcript", "--follow", "--format", "json"]
            }
            transcript_follow::FollowFormat::Text => &["minutes", "transcript", "--follow"],
        };
        let _resume_guard = program_resume::ResumeGuard::register_view(resume_argv);
        let mut stdout = std::io::stdout().lock();
        let mut stderr = std::io::stderr().lock();
        return transcript_follow::follow_transcript(
            &transcript_follow::LiveTranscriptSource,
            options,
            &stop,
            &mut stdout,
            &mut stderr,
        );
    }

    if status {
        let s = minutes_core::live_transcript::session_status();
        if format == "json" {
            println!("{}", serde_json::to_string_pretty(&s)?);
        } else {
            if s.active {
                let source_label = match s.source {
                    Some(minutes_core::live_transcript::TranscriptSource::RecordingSidecar) => {
                        " (from recording)"
                    }
                    _ => "",
                };
                eprintln!(
                    "Live transcript: ACTIVE{} (PID: {})",
                    source_label,
                    s.pid.unwrap_or(0)
                );
            } else if s.disabled.is_some() {
                eprintln!("Live transcript: off for this recording (live_transcript.recording_sidecar = false)");
                eprintln!("  The transcript is written after the recording stops.");
            } else {
                eprintln!("Live transcript: inactive");
            }
            eprintln!("  Lines: {}", s.line_count);
            eprintln!("  Duration: {:.0}s", s.duration_secs);
            if let (Some(diagnostic), None) = (s.diagnostic.as_ref(), s.disabled) {
                eprintln!("  Diagnostic: {}", diagnostic);
            }
            if let Some(remote_audio) = s.remote_audio {
                eprintln!(
                    "  Remote audio: {} (Minutes isn't hearing the other side of this call; live lines are local only)",
                    remote_audio.as_str()
                );
            }
            if let Some(ref p) = s.jsonl_path {
                eprintln!("  File: {}", p);
            }
        }
        return Ok(());
    }

    let lines = match transcript_follow::parse_since_window(since)? {
        transcript_follow::InitialWindow::SinceDurationMs(ms) => {
            minutes_core::live_transcript::read_since_duration(ms)?
        }
        transcript_follow::InitialWindow::SinceLine(n) => {
            minutes_core::live_transcript::read_since_line(n)?
        }
        transcript_follow::InitialWindow::All => minutes_core::live_transcript::read_since_line(0)?,
    };

    if include_current {
        let session = minutes_core::live_transcript::session_status();
        let (capture_relay, draft, capture_relay_error) = match read_current_speech_replay() {
            Ok((relay, draft)) => (Some(relay), draft, None),
            Err(minutes_core::copilot::CaptureRelayError::NotFound) if !session.active => (
                None,
                minutes_core::copilot::RelayDraftSnapshot {
                    current_draft: None,
                    draft_state: minutes_core::copilot::RelayDraftState::None,
                    gap: false,
                },
                None,
            ),
            Err(error) => (
                None,
                minutes_core::copilot::RelayDraftSnapshot {
                    current_draft: None,
                    draft_state: minutes_core::copilot::RelayDraftState::Unavailable,
                    gap: false,
                },
                Some(error.to_string()),
            ),
        };
        let active = session.active || capture_relay.is_some();
        let snapshot = LiveEvidenceSnapshotV1 {
            schema_version: 1,
            active,
            finals: lines,
            current_draft: draft.current_draft,
            draft_state: draft.draft_state,
            capture_relay,
            transcript_status: session,
            capture_relay_error,
            gap: draft.gap,
        };
        if format == "json" {
            println!("{}", serde_json::to_string_pretty(&snapshot)?);
        } else {
            for line in &snapshot.finals {
                let ts = line.ts.format("%H:%M:%S");
                let speaker = line.speaker.as_deref().unwrap_or("?");
                println!("[{}] [{}] {}", ts, speaker, line.text);
            }
            if let Some(draft) = &snapshot.current_draft {
                println!("[current speech, provisional] {}", draft.text);
            } else if let Some(line) = current_speech_summary_line(
                snapshot.active,
                snapshot.draft_state,
                snapshot.transcript_status.disabled,
            ) {
                println!("{line}");
            }
        }
    } else if format == "json" {
        for line in &lines {
            println!("{}", serde_json::to_string(line)?);
        }
    } else {
        for line in &lines {
            let ts = line.ts.format("%H:%M:%S");
            let speaker = line.speaker.as_deref().unwrap_or("?");
            println!("[{}] [{}] {}", ts, speaker, line.text);
        }
    }

    Ok(())
}

#[cfg(not(feature = "whisper"))]
fn cmd_transcript(
    _since: Option<&str>,
    _status: bool,
    _follow: bool,
    _format: Option<&str>,
    _include_current: bool,
) -> Result<()> {
    Err(anyhow::anyhow!(
        "`minutes transcript` requires the `whisper` feature. Reinstall without `--no-default-features` to read live transcripts."
    ))
}
