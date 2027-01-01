use serde::{Deserialize, Serialize};
use std::ffi::OsString;
use std::path::{Path, PathBuf};

// ──────────────────────────────────────────────────────────────
// Config loading precedence:
//   Compiled defaults → config file override → CLI flag override
//
// Config file is OPTIONAL. minutes works without one.
// ──────────────────────────────────────────────────────────────

/// Desktop-only fallback env var used when the Tauri app hydrates an
/// OpenAI-compatible gateway key from macOS Keychain for non-local endpoints.
pub const OPENAI_COMPATIBLE_DESKTOP_API_KEY_ENV: &str = "MINUTES_OPENAI_COMPATIBLE_API_KEY";

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct Config {
    pub output_dir: PathBuf,
    pub transcription: TranscriptionConfig,
    pub diarization: DiarizationConfig,
    pub summarization: SummarizationConfig,
    pub copilot: CopilotConfig,
    pub search: SearchConfig,
    pub daily_notes: DailyNotesConfig,
    pub security: SecurityConfig,
    pub watch: WatchConfig,
    pub assistant: AssistantConfig,
    pub privacy: PrivacyConfig,
    pub consent: ConsentConfig,
    pub screen_context: ScreenContextConfig,
    pub desktop_context: DesktopContextConfig,
    pub calendar: CalendarConfig,
    pub call_detection: CallDetectionConfig,
    pub identity: IdentityConfig,
    pub vault: VaultConfig,
    pub dictation: DictationConfig,
    pub voice: VoiceConfig,
    /// Voice Live spoken assistant (RFC 0007). Distinct from `[voice]`, which is speaker identification.
    pub voice_live: VoiceLiveConfig,
    pub live_transcript: LiveTranscriptConfig,
    pub recording: RecordingConfig,
    pub retention: RetentionConfig,
    pub hooks: HooksConfig,
    pub knowledge: KnowledgeConfig,
    pub palette: PaletteConfig,
    pub global_hotkey: GlobalHotkeyConfig,
    pub notifications: NotificationsConfig,
    pub ui: UiConfig,
    /// Terminal workspace integration (program status reports, RFC 0008).
    pub workspace: WorkspaceConfig,
}

/// Terminal workspace integration.
///
/// `program_status` controls whether `minutes record`, `minutes live` and
/// `minutes process` report what they are doing to the terminal with the
/// Program Status Protocol (OSC 7501). Terminals that implement it, such as
/// Rex, show the report in tab spinners and activity lists; terminals that do
/// not ignore it. Reports are written only when stderr is a terminal and never
/// carry meeting titles, attendees or transcript text. Recognized values:
/// - `"auto"` (default): report when stderr is a terminal.
/// - `"off"`: never report.
///
/// `#[serde(default)]` keeps old `config.toml` files loading.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct WorkspaceConfig {
    /// Program status reporting: `"auto"` or `"off"`.
    pub program_status: String,
}

impl Default for WorkspaceConfig {
    fn default() -> Self {
        Self {
            program_status: "auto".into(),
        }
    }
}

impl WorkspaceConfig {
    /// Whether program status reports are allowed by configuration.
    /// `"off"`, `"false"` and `"never"` (any case) disable them; every other
    /// value counts as `"auto"`.
    pub fn program_status_enabled(&self) -> bool {
        !matches!(
            self.program_status.trim().to_ascii_lowercase().as_str(),
            "off" | "false" | "never"
        )
    }
}

/// UI language / localization preferences.
///
/// `language` controls the display language of the desktop app, the CLI's
/// runtime messages, and the native shell (tray menu, native menus, and
/// system notifications). Recognized values:
/// - `"auto"` (default): detect from the operating-system locale, falling
///   back to English when the OS locale isn't a supported language.
/// - `"en"`: force English (the untranslated source strings).
/// - `"zh-CN"`: Simplified Chinese.
/// - `"pt-BR"`: Brazilian Portuguese.
/// - `"zh-TW"`: Traditional Chinese (Taiwan).
///
/// The `MINUTES_LANG` environment variable overrides this field at runtime,
/// which is handy for one-off CLI invocations. `#[serde(default)]` keeps old
/// `config.toml` files that predate this section loading unchanged.
///
/// The actual string lookup lives in [`crate::i18n`]; this struct is only the
/// persisted preference.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct UiConfig {
    /// Display language: `"auto"`, `"en"`, `"zh-CN"`, `"pt-BR"`, or `"zh-TW"`.
    pub language: String,
    /// Remembered edge anchor for the movable dictation HUD.
    pub dictation_hud_anchor: String,
    /// Remembered edge anchor for the Voice Live HUD.
    pub voice_hud_anchor: String,
}

impl Default for UiConfig {
    fn default() -> Self {
        Self {
            language: "auto".into(),
            dictation_hud_anchor: "top_center".into(),
            voice_hud_anchor: "top_center".into(),
        }
    }
}

/// Quick-Thought global hotkey configuration.
///
/// Mirrors the shortcut-bearing sections (`palette`, `live_transcript`):
/// a `shortcut_enabled` bool plus a `shortcut` chord string. This is the
/// config-file home for the Quick-Thought hotkey that `cmd_set_global_hotkey`
/// and the `quick_thought` slot of `cmd_set_shortcut` write to. The AppState
/// fields `global_hotkey_enabled` / `global_hotkey_shortcut` are seeded from
/// here at startup (see `main.rs`).
///
/// Defaults match the historical startup defaults: disabled, with the first
/// entry of `HOTKEY_CHOICES` (`CmdOrCtrl+Shift+M`) as the chord. `#[serde(default)]`
/// keeps `Config::load()` working on older `config.toml` files that predate
/// this section.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct GlobalHotkeyConfig {
    /// Whether the Quick-Thought global hotkey is enabled.
    pub shortcut_enabled: bool,
    /// The hotkey chord string (e.g., "CmdOrCtrl+Shift+M").
    pub shortcut: String,
}

impl Default for GlobalHotkeyConfig {
    fn default() -> Self {
        Self {
            shortcut_enabled: false,
            shortcut: "CmdOrCtrl+Shift+M".into(),
        }
    }
}

/// Notification preferences.
///
/// `completion_enabled` controls the system notification fired when a
/// recording finishes processing. Defaults to `true` to preserve the
/// historical behavior (AppState previously seeded `AtomicBool::new(true)`).
/// `copilot_critical_enabled` is deliberately opt-in: the Coach HUD is the
/// primary advice surface, and system notifications are reserved for critical
/// advice while that HUD is hidden. `#[serde(default)]` keeps old
/// `config.toml` files loading.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct NotificationsConfig {
    /// Whether the "processing complete" notification is shown.
    pub completion_enabled: bool,
    /// Whether critical Coach advice may notify while the HUD is hidden.
    pub copilot_critical_enabled: bool,
}

impl Default for NotificationsConfig {
    fn default() -> Self {
        Self {
            completion_enabled: true,
            copilot_critical_enabled: false,
        }
    }
}

/// Command palette configuration.
///
/// The palette is the keyboard-first command surface introduced in v0.11.
/// Both fresh installs and upgrades default `shortcut_enabled` to
/// `true`. The Tauri desktop app fires a one-shot system notification
/// on the first launch that registers the shortcut so users with a
/// real conflict (VS Code Delete Line, JetBrains Push, etc.) hear
/// about the new binding immediately and can disable it from the
/// Settings UI in one click. The first-run marker file lives at
/// `~/.minutes/palette_first_run_shown` and only commits after the
/// notification is dispatched successfully — see
/// `commands::maybe_show_palette_first_run_notice` for the details.
///
/// An earlier draft of this struct used a different design where
/// `Config::load_with_migrations` flipped `shortcut_enabled` to
/// `false` for upgraders. Dogfood feedback rejected that as
/// undiscoverable: opt-in via `config.toml` is invisible, and the
/// settings UI for the palette didn't exist yet. The current design
/// pairs default-on with a visible Settings UI surface and a
/// first-run notification.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct PaletteConfig {
    /// Whether the global palette shortcut is enabled.
    pub shortcut_enabled: bool,
    /// The palette shortcut string (e.g., "CmdOrCtrl+Shift+K").
    pub shortcut: String,
}

impl Default for PaletteConfig {
    fn default() -> Self {
        // Both fresh installs and upgrades use this value. The
        // upgrade migration in `load_with_migrations` only persists
        // the section to disk so it's discoverable in `config.toml`;
        // it does NOT flip the bool.
        Self {
            shortcut_enabled: true,
            shortcut: "CmdOrCtrl+Shift+K".into(),
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct VoiceConfig {
    /// Whether voice matching/identification is enabled at all.
    pub enabled: bool,
    /// Cosine-similarity threshold for matching an embedding to a profile.
    pub match_threshold: f32,
    /// Whether to write per-meeting `.embeddings` sidecars (512-d identity
    /// vectors, stored locally at 0600). Needed for backfill/enrollment from
    /// history. Local-only; never transmitted.
    pub store_meeting_embeddings: bool,
    /// Whether to passively capture candidate voiceprints from high-confidence
    /// speaker confirmations. Candidates are quarantined and NEVER affect
    /// matching until explicitly promoted. Off by default (biometric-safe):
    /// only manual enrollment and explicit confirm-with-save create trusted
    /// samples unless the user turns this on.
    pub passive_candidate_capture: bool,
    /// How many days to retain unpromoted passive candidates before they are
    /// swept. Only meaningful when `passive_candidate_capture` is enabled.
    pub candidate_retention_days: u32,
    /// Whether restricted/sensitive meetings may contribute to voice learning.
    /// Off by default: a restricted meeting's embedding is a biometric
    /// derivative of restricted content and inherits its sensitivity, so it is
    /// excluded from passive capture and backfill unless explicitly opted in.
    pub restricted_meetings_eligible: bool,
    /// Whether to retain embeddings for non-self (other-participant) speakers.
    /// Off by default: Minutes keeps a one-way identity vector for *you* and
    /// your explicitly enrolled people, not for every voice it hears.
    pub retain_non_self_embeddings: bool,
}

impl Default for VoiceConfig {
    fn default() -> Self {
        Self {
            enabled: true,
            match_threshold: 0.65,
            // Current behavior: sidecars are written (local, 0600) so
            // enrollment-from-history works.
            store_meeting_embeddings: true,
            // Biometric-safe defaults: no passive capture, restricted meetings
            // and non-self voices excluded, until the user opts in.
            passive_candidate_capture: false,
            candidate_retention_days: 30,
            restricted_meetings_eligible: false,
            retain_non_self_embeddings: false,
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct TranscriptionConfig {
    /// Transcription engine preference: "auto" (default), "whisper", "sherpa",
    /// "transcribe" (opt-in supervised transcribe.cpp GGUF plugin, RFC 0010),
    /// "tinyasr" (opt-in pure-Rust supervised TinyASR worker, RFC 0012),
    /// "parakeet", "apple-speech", or "openai-compatible" (remote batch only).
    /// Auto selects sherpa Parakeet v3 only on
    /// Apple Silicon when the engine is compiled and the model is installed;
    /// otherwise it resolves to Whisper.
    pub engine: String,
    /// Explicit batch-only remote endpoint. No provider is contacted by auto.
    pub openai_compatible_base_url: String,
    pub openai_compatible_model: String,
    /// Environment variable NAME only; never store the credential here.
    pub openai_compatible_api_key_env: String,
    /// Maximum complete multipart upload size in bytes (default: 25 MB).
    pub openai_compatible_max_upload_bytes: usize,
    pub model: String,
    pub model_path: PathBuf,
    pub min_words: usize,
    /// Suppress high-confidence microphone echoes of contemporaneous system
    /// speech in independent-source final transcription. Default: true.
    /// Set false to retain every source line, including echo duplicates.
    pub cross_source_echo_suppression: bool,
    pub language: Option<String>,
    /// Silero VAD model name (resolved under model_path, e.g. "silero-v6.2.0" -> ggml-silero-v6.2.0.bin).
    /// Set to empty string to disable VAD (falls back to energy-based silence stripping).
    pub vad_model: String,
    /// VAD engine for the recording sidecar.
    ///
    /// **`"whisper-silero"` (default)**: whisper-rs's bundled Silero,
    /// full-buffer rescan per 100 ms call. About 10 ms per call on Apple
    /// Silicon, so it keeps up comfortably. Did not show the longer-chunk
    /// regression class in the 20-WAV screen described below.
    ///
    /// **`"ort-silero"` (opt-in, known-risk experimental)**: streaming
    /// Silero via ort, O(new_audio) per call and about 2x faster than
    /// whisper-silero on the sidecar's hot path (median 2.16x on the same
    /// 20-WAV screen). Requires a build with the `vad-ort` feature AND
    /// `silero-vad-v6.2.0.onnx` in `model_path`; the release desktop app
    /// has neither, so setting this there only produces a startup warning
    /// and the whisper-silero fallback. A 20-WAV stratified screen of
    /// internal meeting audio truncated to 5 min each found 6/20 samples
    /// with at least one substantive regression vs whisper-silero (Wilson
    /// 95% CI [15%, 52%] per WAV, about 1.4% per utterance): named-entity
    /// loss (`"Claude"` -> `"cloth"`), nonword hallucination at chunk
    /// boundaries, and content-word loss in the first ~30 s. FSM tuning
    /// (max-chunk cap or chunk-boundary smoothing) is needed before it can
    /// be the default again; see `docs/plans/vad-refactor.md` and the
    /// harness at `crates/core/examples/dogfood_vad_engines.rs`.
    ///
    /// This was the default from May to September 2026. It went back to
    /// whisper-silero because every shipped build fell through to
    /// whisper-silero anyway, silently, which left the config describing an
    /// engine nobody was running.
    ///
    /// **Fallback chain**: when `"ort-silero"` is requested but the
    /// `vad-ort` feature is off OR the ONNX is missing, the dispatcher logs
    /// a warning and falls through to `"whisper-silero"`. Unknown values log
    /// and fall through to `"whisper-silero"` as well. Energy is the
    /// dispatcher's emergency fallback; not a user-selectable engine here.
    pub vad_engine: String,
    /// Enable noise reduction before transcription. Uses DeepFilterNet3 when
    /// installed (`denoise_engine = "auto"` or `"deepfilternet3"`), falling
    /// back to nnnoiseless (RNNoise) when compiled with the `denoise` feature.
    /// Default: true.
    pub noise_reduction: bool,
    /// Speech enhancement engine when `noise_reduction = true`:
    /// - `"auto"` (default): use DeepFilterNet3 (48 kHz ONNX, MIT) if installed,
    ///   else fall back to `nnnoiseless` (RNNoise) when compiled with `denoise`.
    /// - `"deepfilternet3"`: use DeepFilterNet3 only (install via `minutes setup --enhance`).
    /// - `"rnnoise"`: force legacy `nnnoiseless` even if DeepFilterNet3 is installed.
    /// - `"off"`: disable noise reduction even when `noise_reduction = true`.
    pub denoise_engine: String,
    /// Opt-in voiceprint-gated Target Speaker Extraction (`MossFormer2-SS-16K`
    /// paired with the enrolled `WeSpeaker CAM++` voiceprint) for noisy-room
    /// dictation and bleed cleanup. Only runs on dictation and on your own
    /// microphone stem of a dual-source recording, never on a mixed meeting or
    /// the call stem, because it removes whoever talks over the enrolled voice.
    /// Bypasses clean solo speech automatically
    /// and abstains when voiceprint separation is ambiguous. Install the model
    /// via `minutes setup --enhance --model mossformer2-tse`. Default: false.
    pub target_speaker_extraction: bool,
    /// Allow compressed imports (m4a/mp3/ogg and friends) to fall back to the
    /// bounded Symphonia decode worker when ffmpeg is not installed.
    ///
    /// Default: true. ffmpeg stays preferred whenever it is available because
    /// its AAC decoder avoids the non-English hallucination loops in issue #21.
    /// This exists so a user who never installed ffmpeg keeps the behaviour
    /// they had before the conversation-trust work, notably `minutes watch`
    /// over iPhone voice memos, which are `.m4a`. Set false to refuse the
    /// extra decoder and require ffmpeg.
    pub compressed_decode_fallback: bool,
    /// Optional explicit CPU thread count for Whisper transcription (`1..=32`).
    /// When omitted (`None`), Minutes uses physical CPU cores (bounded by
    /// available parallelism and capped at 8) to avoid SMT contention (#1485).
    pub whisper_threads: Option<u32>,
    /// Path or name of the parakeet.cpp binary (resolved via PATH if not absolute).
    pub parakeet_binary: String,
    /// Parakeet model type: "tdt-ctc-110m", "tdt-600m".
    pub parakeet_model: String,
    /// Directory holding the sherpa-onnx parakeet-v3 model files (encoder/decoder/
    /// joiner `.onnx` + `tokens.txt`) for the opt-in `engine-sherpa` engine. Empty
    /// resolves to the default models dir (or the `MINUTES_SHERPA_MODEL_DIR` override).
    pub sherpa_model_dir: String,
    /// Verified GGUF catalog model ID for `engine = "transcribe"` (RFC 0010).
    /// Default: `"parakeet-tdt-0.6b-v3-q8_0"`.
    #[serde(default = "default_transcribe_model")]
    pub transcribe_model: String,
    /// Compute backend preference for `engine = "transcribe"`:
    /// `"auto"` (default: GPU where supported with CPU fallback), `"metal"`, or `"cpu"`.
    #[serde(default = "default_transcribe_backend")]
    pub transcribe_backend: String,
    /// Curated TinyASR language pack ID for `engine = "tinyasr"` (RFC 0012).
    /// Default: `"en-es-it-pt"`.
    #[serde(default = "default_tinyasr_pack")]
    pub tinyasr_pack: String,
    /// Maximum number of knowledge-graph phrases to pass via `--boost`.
    /// Set to 0 to disable phrase boosting. Default: off until tuned further.
    pub parakeet_boost_limit: usize,
    /// Score passed to parakeet.cpp `--boost-score` when boost phrases are active.
    pub parakeet_boost_score: f32,
    /// Enable parakeet.cpp fp16 inference on the GPU path.
    ///
    /// This lowers memory use, but on the current process-per-transcription
    /// runtime it can add noticeable cold-start latency because the model is
    /// cast to fp16 on each run.
    pub parakeet_fp16: bool,
    /// Warm Parakeet example-server sidecar: `None` (default) = auto.
    ///
    /// Auto can enable the sidecar when parakeet is selected and the
    /// `example-server` binary resolves, but the current pathname-only server
    /// protocol cannot receive Minutes' anonymous/sealed private-audio
    /// capability. Linux descriptor inheritance is also unavailable because
    /// ordinary exec resets child dumpability and exposes a race through
    /// `/proc/<pid>/fd`. Every platform therefore reports Parakeet unavailable
    /// and falls back to Whisper until the CLI can receive sealed bytes/stdin
    /// or acknowledges a post-exec descriptor-isolation protocol. Explicit `true`
    /// records intent but cannot bypass that safety gate (#295). Use
    /// `parakeet_sidecar::sidecar_enabled_effective()` to read the decision;
    /// never branch on this raw field.
    ///
    /// On-disk forms: absent or `"auto"` = auto; `true`/`"on"` = forced on;
    /// `"off"` = forced off. A legacy bool `false` is treated as auto, because
    /// pre-0.18.8 full-struct saves wrote `= false` into every config file
    /// while the key had no UI — it was a serializer artifact, never intent
    /// (#295). Deliberate forced-off therefore serializes as the string
    /// `"off"`, which the legacy serializer could never have written.
    #[serde(
        default,
        deserialize_with = "de_sidecar_tristate",
        serialize_with = "ser_sidecar_tristate",
        skip_serializing_if = "Option::is_none"
    )]
    pub parakeet_sidecar_enabled: Option<bool>,
    /// Clear the persistent parakeet fp16 blacklist before the next sidecar start.
    ///
    /// This is useful after upgrading the parakeet binary to a version that may
    /// have fixed prior fp16 startup crashes.
    pub parakeet_fp16_blacklist_reset: bool,
    /// SentencePiece vocab filename (resolved under model_path/parakeet/).
    ///
    /// If left at the default generic name, Minutes still prefers model-specific
    /// tokenizer files such as `tdt-ctc-110m.tokenizer.vocab` when they exist.
    pub parakeet_vocab: String,
    /// Cap (in seconds) on streaming-whisper partial transcriptions.
    ///
    /// Streaming whisper re-transcribes the entire accumulated utterance every
    /// 2s for full-context partials. Cost is O(buffer_len) per partial, so a
    /// long uninterrupted monologue will eventually take longer to transcribe
    /// than the partial interval and saturate the CPU. When the accumulated
    /// buffer exceeds this many seconds, partial passes are skipped — the
    /// utterance still finalizes correctly via VAD/silence detection or the
    /// caller's own utterance cap (`dictation.max_utterance_secs` or
    /// `live_transcript.max_utterance_secs`); the live transcript just stops
    /// refreshing during the long stretch.
    ///
    /// Default 30s matches the design note in `streaming_whisper.rs`. Raise
    /// for long-form dictation; lower if you still see CPU pressure.
    pub partial_max_secs: u32,
    /// Post-pass person-name correction mode. Off by default.
    #[serde(default)]
    pub name_correction: NameCorrectionMode,
    /// Apple Speech shadow mode: attempt Apple Speech alongside Whisper for
    /// measurement only, log the comparison, and never affect the user-visible
    /// transcript or recording. Off by default and independent of the product
    /// transport gate (`apple_speech_private_audio_transport_supported`) — this
    /// is the activation plan's Phase 6 shadow switch, not an activation. Even
    /// when true, an attempt only happens on capable macOS where the worker is
    /// available; everywhere else it is a no-op.
    #[serde(default)]
    pub apple_speech_shadow: bool,
}

fn default_transcribe_model() -> String {
    crate::transcribe_engine::DEFAULT_TRANSCRIBE_MODEL_ID.into()
}

fn default_transcribe_backend() -> String {
    crate::transcribe_engine::DEFAULT_TRANSCRIBE_BACKEND.into()
}

fn default_tinyasr_pack() -> String {
    crate::tinyasr_engine::DEFAULT_TINYASR_PACK_ID.into()
}

pub const VALID_PARAKEET_MODELS: &[&str] = &["tdt-ctc-110m", "tdt-600m"];

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct DiarizationConfig {
    pub engine: String,
    pub model_path: PathBuf,
    /// Diarization model set: "legacy" (default) or "community-1".
    /// Kept separate from `embedding_model` so opting into community-1
    /// selects its compatible segmentation + embedding pair atomically.
    pub model: String,
    /// Cosine similarity threshold for speaker matching (0.0–1.0).
    /// Lower values merge more aggressively; higher values create more speakers.
    pub threshold: f32,
    /// Speaker embedding model: "cam++" (default) or "cam++-lm".
    /// CAM++_LM has ~12% lower EER on benchmarks but produces lower cosine
    /// similarities, so `voice.match_threshold` must be lowered (~0.1–0.2)
    /// for voice enrollment matching to work reliably.
    pub embedding_model: String,
    /// Correlation threshold (0.0–1.0) above which stem-based diarization
    /// collapses voice + system stems to a single speaker. The check
    /// assumes high cross-stem correlation means one person bleeding into
    /// both sources (self-monitor / headphone leak), but it misfires for
    /// open-speaker mic setups (Studio Display Mic, laptop mic, desk USB
    /// mic near speakers) where the mic acoustically picks up multi-
    /// speaker system audio from a Zoom/Meet call. Raise to 1.0 or higher
    /// to disable the collapse and rely on per-window energy attribution.
    /// Default 0.85 preserves historical behavior.
    pub stem_correlation_threshold: f32,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct SummarizationConfig {
    pub engine: String,
    pub agent_command: String,
    /// Timeout for the `engine = "agent"` subprocess call (in seconds).
    /// For long transcripts on local LLM agents (e.g. opencode running
    /// against a 60k+ char input), the default 300s can be too short.
    /// Issue #243: when this budget is exceeded the pipeline emits a
    /// `processing_warnings` entry and promotes status to `degraded`.
    pub agent_timeout_secs: u64,
    /// Global HTTP timeout (seconds) for LLM summarization API requests
    /// (Ollama, OpenAI-compatible local llama.cpp servers, Claude, OpenAI,
    /// Mistral). Default 120s; raise for CPU-only local models (#1484).
    /// Clamped to [10, 3600] at the call site.
    pub http_timeout_secs: u64,
    /// Timeout (seconds) for the Level-1 speaker-mapping LLM call specifically.
    /// Speaker mapping is a tiny JSON classification task, not a full agent run,
    /// so it gets a much tighter bound than `agent_timeout_secs`. Issue #382: the
    /// agent path could hang the full (previously hardcoded 120s) budget on MCP
    /// init and ship meetings anonymous. Clamped to [5, 120] at the call site.
    pub speaker_mapping_timeout_secs: u64,
    pub chunk_max_tokens: usize,
    pub ollama_url: String,
    pub ollama_model: String,
    /// Optional explicit CPU thread count passed to Ollama as `num_thread`
    /// for post-record local inference. When omitted or zero, Ollama uses its
    /// own server default.
    pub ollama_threads: Option<u32>,
    pub openai_compatible_base_url: String,
    pub openai_compatible_model: String,
    pub openai_compatible_api_key_env: String,
    pub mistral_model: String,
    pub language: String,
}

/// Real-time copilot configuration.
///
/// This is deliberately separate from [`SummarizationConfig`]: the copilot is
/// a latency-bounded, failure-isolated event-stream consumer, while meeting
/// summarization is a post-processing pipeline. `auto-local` is resolved from
/// live provider probes at session start rather than a platform preference
/// list.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct CopilotConfig {
    /// Permit hosts to auto-start the copilot. An explicit CLI start is still
    /// treated as intentional one-session activation when this is false.
    pub enabled: bool,
    /// Default presentation surface (`tui` or `stdout`).
    pub surface: String,
    /// Default per-session coaching policy. The CLI `--mode` flag overrides it.
    pub mode: String,
    /// Fast-lane provider. `auto-local` measures every eligible provider.
    pub fast_provider: String,
    /// Model name sent to the fast provider.
    pub fast_model: String,
    /// Hard opt-in gate for future cloud provider implementations.
    pub allow_cloud: bool,
    /// Optional default outcome the user wants Coach to optimize for.
    pub meeting_goal: Option<String>,
    /// How a desktop host should offer Coach at recording start.
    pub arming_behavior: CopilotArmingBehavior,
    /// Limit Coach notifications to suggestions marked as critical.
    pub critical_notifications_only: bool,
    /// Whether the desktop first-run Coach explainer has been dismissed.
    pub onboarding_seen: bool,
    /// Lifetime of a rendered nudge.
    pub nudge_ttl_ms: u64,
    /// End-to-end fast-lane latency budget and provider timeout.
    pub target_latency_ms: u64,
    /// Whether graph/search history is assembled into the battle card.
    pub history_grounding: bool,
    /// Enable ephemeral in-process partial evidence for a copilot-owned live
    /// session. External capture and non-streaming backends remain final-only.
    pub live_partials: bool,
    /// Coalesce fast partial corrections before starting a model request.
    pub partial_debounce_ms: u64,
    /// Slow strategy refresh cadence, clamped to 30–90 seconds by the runner.
    pub depth_refresh_secs: u64,
    /// Minimum cadence for stable-final grounding refreshes. Topic shifts bypass it.
    pub grounding_refresh_secs: u64,
}

/// The former one-size-fits-all Coach default. Setup treats this as an
/// unselected legacy value so upgrades are retuned instead of preserving it as
/// a user override.
pub const LEGACY_COPILOT_MODEL: &str = "llama3.2";

/// Portable fallback used before hardware-aware setup has run. It is also the
/// lowest manifest model, so setup is free to replace it with a stronger tier.
pub const DEFAULT_COPILOT_MODEL: &str = "qwen3.5:4b";

/// One hardware tier in the reviewed Coach model manifest.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct CopilotModelTier {
    pub name: &'static str,
    pub min_ram_gb: u64,
    pub apple_silicon_model: &'static str,
    pub portable_model: &'static str,
    pub approx_download_gb: u64,
    pub notes: &'static str,
}

impl CopilotModelTier {
    pub fn model_for(self, apple_silicon: bool) -> &'static str {
        if apple_silicon {
            self.apple_silicon_model
        } else {
            self.portable_model
        }
    }
}

/// Reviewed July 2026 Coach defaults, ordered strongest-first. The RAM
/// thresholds intentionally sit above each model artifact's working set so
/// higher tiers retain at least 25% headroom for transcription, Minutes, and a
/// meeting workload. The modest tier is the no-smaller-model fallback.
pub const COPILOT_MODEL_TIERS: &[CopilotModelTier] = &[
    CopilotModelTier {
        name: "beast",
        min_ram_gb: 64,
        apple_silicon_model: "qwen3.5:35b-a3b-nvfp4",
        portable_model: "qwen3.5:35b-a3b",
        approx_download_gb: 22,
        notes: "highest-quality sparse model for high-memory machines",
    },
    CopilotModelTier {
        name: "strong",
        min_ram_gb: 32,
        apple_silicon_model: "gemma4:26b-mlx",
        portable_model: "gemma4:26b",
        approx_download_gb: 18,
        notes: "complete coaching nudges with a sparse active working set",
    },
    CopilotModelTier {
        name: "mainstream",
        min_ram_gb: 16,
        apple_silicon_model: "qwen3.5:9b-mlx",
        portable_model: "qwen3.5:9b",
        approx_download_gb: 9,
        notes: "focused single-question coaching for mainstream machines",
    },
    CopilotModelTier {
        name: "modest",
        min_ram_gb: 0,
        apple_silicon_model: "qwen3.5:4b-mlx",
        portable_model: DEFAULT_COPILOT_MODEL,
        approx_download_gb: 4,
        notes: "smallest reviewed model; used when no higher tier fits",
    },
];

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CopilotModelProbeResult {
    pub model_tag: String,
    pub within_budget: bool,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CopilotModelDecision {
    UserOverride {
        model_tag: String,
    },
    ProbeManifest {
        tier: &'static str,
        model_tag: &'static str,
        approx_download_gb: u64,
    },
    SelectedManifest {
        tier: &'static str,
        model_tag: &'static str,
        approx_download_gb: u64,
    },
    NoManifestModelWithinBudget,
}

/// Pure setup decision: preserve an explicit override, otherwise start at the
/// strongest RAM tier and step down past every failed latency probe.
pub fn decide_copilot_model(
    ram_gb: u64,
    apple_silicon: bool,
    user_override: Option<&str>,
    probe_results: &[CopilotModelProbeResult],
) -> CopilotModelDecision {
    if let Some(model_tag) = user_override.map(str::trim).filter(|tag| !tag.is_empty()) {
        return CopilotModelDecision::UserOverride {
            model_tag: model_tag.to_string(),
        };
    }

    let first_fitting = COPILOT_MODEL_TIERS
        .iter()
        .position(|tier| ram_gb >= tier.min_ram_gb)
        .unwrap_or(COPILOT_MODEL_TIERS.len() - 1);
    for tier in &COPILOT_MODEL_TIERS[first_fitting..] {
        let model_tag = tier.model_for(apple_silicon);
        match probe_results
            .iter()
            .find(|probe| probe.model_tag.eq_ignore_ascii_case(model_tag))
        {
            Some(probe) if probe.within_budget => {
                return CopilotModelDecision::SelectedManifest {
                    tier: tier.name,
                    model_tag,
                    approx_download_gb: tier.approx_download_gb,
                };
            }
            Some(_) => continue,
            None => {
                return CopilotModelDecision::ProbeManifest {
                    tier: tier.name,
                    model_tag,
                    approx_download_gb: tier.approx_download_gb,
                };
            }
        }
    }
    CopilotModelDecision::NoManifestModelWithinBudget
}

pub fn copilot_manifest_contains(model_tag: &str) -> bool {
    let model_tag = model_tag.trim();
    COPILOT_MODEL_TIERS.iter().any(|tier| {
        tier.apple_silicon_model.eq_ignore_ascii_case(model_tag)
            || tier.portable_model.eq_ignore_ascii_case(model_tag)
    })
}

/// Recording-start behavior for desktop Coach hosts.
///
/// `Off` keeps manual Coach starts available; it only suppresses automatic
/// startup and the per-meeting prompt.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "kebab-case")]
pub enum CopilotArmingBehavior {
    Automatic,
    #[default]
    AskEachMeeting,
    Off,
}

impl CopilotArmingBehavior {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Automatic => "automatic",
            Self::AskEachMeeting => "ask-each-meeting",
            Self::Off => "off",
        }
    }
}

impl CopilotConfig {
    /// Normalize the configured routing request. Actual provider resolution is
    /// performed from live health/latency/capacity probes at session start.
    pub fn resolved_fast_provider(&self) -> &str {
        match self.fast_provider.trim() {
            "" | "auto-local" => "auto-local",
            provider => provider,
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct SearchConfig {
    pub engine: String,
    pub qmd_collection: Option<String>,
    /// Local semantic search ("Related by meaning"). Off by default: it
    /// downloads a 310 MB model and keeps a vector index of your meetings
    /// under `~/.minutes/semantic` (restricted meetings are never indexed).
    pub semantic: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct DailyNotesConfig {
    pub enabled: bool,
    pub path: PathBuf,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(default)]
pub struct SecurityConfig {
    pub allowed_audio_dirs: Vec<PathBuf>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct WatchConfig {
    pub paths: Vec<PathBuf>,
    pub extensions: Vec<String>,
    pub r#type: String,
    pub diarize: bool,
    pub delete_source: bool,
    pub settle_delay_ms: u64,
    /// Files shorter than this duration route as Memo (skip diarization).
    /// Set to 0 to disable duration-based routing (use `type` config instead).
    pub dictation_threshold_secs: u64,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct ScreenContextConfig {
    pub enabled: bool,
    pub interval_secs: u64,
    pub keep_after_summary: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct DesktopContextConfig {
    pub enabled: bool,
    pub capture_window_titles: bool,
    pub capture_browser_context: bool,
    pub allowed_apps: Vec<String>,
    pub denied_apps: Vec<String>,
    // Domain allow/deny lists were removed in the #295-era drift sweep: the
    // fields were parsed and settable but enforced nowhere (browser capture
    // is window-title-only in v1; URLs and domains are never collected).
    // Reintroduce together with actual enforcement if browser-context
    // capture ever graduates.
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct PrivacyConfig {
    pub hide_from_screen_share: bool,
}

/// Consent affordance for meeting capture.
///
/// Minutes records full local transcripts; some meeting contexts require
/// participant notice before capture. This config controls the pre-record
/// reminder/gate and the disclosure script. It is a privacy aid, not a
/// determination about requirements.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct ConsentConfig {
    /// off | remind | require. Default `remind`.
    pub mode: ConsentMode,
    /// One-line script the user can read aloud or paste before recording.
    pub disclosure_script: String,
    /// Optional default basis stamped into frontmatter when the user does not
    /// pass one, such as a team with notice baked into every calendar invite.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub default_basis: Option<String>,
}

/// Pre-record consent prompt behavior.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum ConsentMode {
    Off,
    #[default]
    Remind,
    Require,
}

/// Post-pass name correction behavior.
///
/// `Conservative` corrects transcript name-tokens toward the expected-name pool
/// (attendees, identity, vocabulary) only on high-confidence, unique matches,
/// and records the raw token in frontmatter provenance (never a silent rewrite).
/// Off by default.
///
/// The aggressive (different-first-letter / short-token) tier is gated to
/// confirmed meeting participants (attendees + High-confidence attributed
/// speakers, i.e. speaker-turn context), so it never rewrites toward a name
/// that is merely in the vocabulary/graph but not in this meeting. The
/// conservative tier (accent restoration / same-first-letter) applies to any
/// pool name.
///
/// Known residual: when a name spoken in the meeting is NOT in the pool but is
/// within ~2 edits of a confirmed participant and sits in a name slot (e.g. a
/// guest "Brett" near attendee "Geert"), it can still be corrected. This is
/// inherent to fuzzy correction; it is mitigated by being off by default, the
/// participant gate, requiring a unique match, and preserving the raw token in
/// provenance. Default-on promotion should wait on a real-audio evaluation.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum NameCorrectionMode {
    #[default]
    Off,
    Conservative,
}

/// Retention policy for raw audio artifacts.
///
/// Product stance: markdown transcripts and structured memory are the durable
/// library. Raw audio is a temporary recovery/reprocessing layer unless a user
/// explicitly pins it.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct RetentionConfig {
    /// Keep successful recording audio for this many days by default.
    pub successful_audio_days: u32,
    /// Keep failed/needs-review audio longer so the user can recover it.
    pub failed_audio_days: u32,
    /// Keep audio for `sensitivity: restricted` meetings for this many days.
    ///
    /// Restricted meetings carry sensitive content, so their audio is held on a
    /// tighter window than the normal `successful_audio_days`. The sensitivity
    /// tier takes precedence over success/failure classification. An explicit
    /// `audio_retention: pinned` in frontmatter still wins (operator intent),
    /// and as with all retention, deletion only happens on `minutes cleanup
    /// --apply` (or if `auto_cleanup` is enabled); the default is preview-only.
    pub restricted_audio_days: u32,
    /// Honor `audio_retention: pinned` in meeting frontmatter.
    pub keep_pinned_audio: bool,
    /// Whether automatic runners may apply the policy (delete candidates)
    /// without an explicit `minutes cleanup --apply`.
    pub auto_cleanup: bool,
    /// Whether the desktop app runs cleanup at launch. Requires
    /// `auto_cleanup` too; either flag alone never deletes anything.
    pub cleanup_on_startup: bool,
    /// Surface a storage warning when raw audio exceeds this many GiB.
    pub warn_above_gb: u64,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct AssistantConfig {
    pub agent: String,
    pub agent_args: Vec<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct CalendarConfig {
    pub enabled: bool,
    /// When true, and a recording overlaps a scheduled calendar event, use that
    /// event's title as the meeting title (overriding the AI-generated title).
    /// Opt-in; defaults to false to preserve existing behavior.
    pub use_event_title_for_meeting_title: bool,
    /// Drop events whose title contains any of these substrings
    /// (case-insensitive), e.g. "focus time" or "lunch". Empty by default.
    pub ignore_title_contains: Vec<String>,
    /// When true, drop events that have neither attendees nor a meeting URL,
    /// such as personal blocks and reminders. Opt-in; defaults to false.
    pub require_attendees_or_url: bool,
    /// Drop every event from these calendars (case-insensitive name match),
    /// e.g. a shared family calendar. Only applies when the calendar source
    /// reports calendar names (the EventKit helper does). Empty by default.
    pub ignore_calendars: Vec<String>,
}

impl Default for CalendarConfig {
    fn default() -> Self {
        Self {
            enabled: true,
            use_event_title_for_meeting_title: false,
            ignore_title_contains: Vec::new(),
            require_attendees_or_url: false,
            ignore_calendars: Vec::new(),
        }
    }
}

impl Default for PrivacyConfig {
    fn default() -> Self {
        Self {
            hide_from_screen_share: true,
        }
    }
}

impl Default for ConsentConfig {
    fn default() -> Self {
        Self {
            mode: ConsentMode::Remind,
            disclosure_script: "Heads up: I'm using Minutes to transcribe this conversation locally on my device for my own notes. Let me know if you'd prefer I didn't.".into(),
            default_basis: None,
        }
    }
}

impl Default for RetentionConfig {
    fn default() -> Self {
        Self {
            successful_audio_days: 30,
            failed_audio_days: 90,
            restricted_audio_days: 7,
            keep_pinned_audio: true,
            auto_cleanup: false,
            cleanup_on_startup: false,
            warn_above_gb: 2,
        }
    }
}

impl Default for DesktopContextConfig {
    fn default() -> Self {
        Self {
            enabled: false,
            capture_window_titles: true,
            capture_browser_context: false,
            allowed_apps: vec![],
            denied_apps: vec![],
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct CallDetectionConfig {
    pub enabled: bool,
    pub poll_interval_secs: u64,
    pub cooldown_minutes: u64,
    pub apps: Vec<String>,
    /// Opt in to native call recording without clicking the detection banner.
    pub auto_record: bool,
    /// Bring the main Minutes window to the front when an automatic call
    /// recording starts. When false, rely on the OS notification and tray
    /// indicator instead (falling back to raising the window if notifications
    /// are denied or fail to send). Default: true.
    pub show_window_on_auto_record: bool,
    /// Desktop app names eligible for auto-record. An empty list starts nothing.
    pub auto_record_apps: Vec<String>,
    /// When a call that the detector started a recording for ends, show a
    /// countdown banner that auto-stops the recording. Default: false.
    /// Named for the behavior (an assistive prompt, not a silent hard stop);
    /// people often keep recording 30-90s past hangup for takeaways.
    pub stop_when_call_ends: bool,
    /// Seconds the user has to cancel auto-stop before it fires.
    /// Only meaningful when `stop_when_call_ends` is true. Default: 30.
    pub call_end_stop_countdown_secs: u64,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(default)]
pub struct IdentityConfig {
    pub name: Option<String>,
    /// Single primary email. Retained for backwards compatibility with
    /// existing `config.toml` files. New configs should prefer `emails`.
    pub email: Option<String>,
    /// All email addresses the user sends from. Folded onto the canonical
    /// person entity so calendar attendees arriving as
    /// `you@work.com`/`you@personal.com` don't spawn duplicate people.
    pub emails: Vec<String>,
    /// Alternate name forms (nicknames, formal variants) for the user.
    /// Example: name="Mat", aliases=["Mathieu", "Matthew"]. Used for the
    /// same fold as `emails` so `mathieu@x.com` → `Mathieu` → canonical
    /// `Mat`.
    pub aliases: Vec<String>,
}

impl IdentityConfig {
    /// Every string that should map to the user's canonical entity:
    /// the legacy `email`, all `emails`, and all `aliases`. Duplicates
    /// and empties are filtered. Case-insensitive de-duplication.
    pub fn all_user_aliases(&self) -> Vec<String> {
        let mut seen = std::collections::HashSet::new();
        let mut out = Vec::new();
        let mut push = |s: &str| {
            let trimmed = s.trim();
            if trimmed.is_empty() {
                return;
            }
            if seen.insert(trimmed.to_ascii_lowercase()) {
                out.push(trimmed.to_string());
            }
        };
        if let Some(email) = &self.email {
            push(email);
        }
        for email in &self.emails {
            push(email);
        }
        for alias in &self.aliases {
            push(alias);
        }
        out
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct DictationConfig {
    pub experience: crate::dictation_experience::DictationExperience,
    /// Final-text engine: "auto" (Parakeet v3 where installed and the
    /// language fits, otherwise Whisper), "whisper", "sherpa" (Parakeet v3),
    /// "transcribe" (opt-in persistent supervised transcribe.cpp worker),
    /// or the retained "apple-speech" / "parakeet" values.
    pub backend: String,
    /// Catalog model ID used when `backend = "transcribe"` (RFC 0011).
    /// Defaults to `parakeet-unified-en-0.6b-q8_0` (English streaming).
    pub transcribe_model: String,
    /// Streaming latency preset used when `backend = "transcribe"` selects a
    /// streaming-capable model (RFC 0011 Section 3.4; `70-1-0` is excluded).
    pub transcribe_stream_preset: String,
    /// Set once the one-time move from the old "whisper" default to "auto"
    /// has run, so a later deliberate choice of Whisper is left alone.
    pub auto_engine_migrated: bool,
    pub destination: String,
    pub accumulate: bool,
    pub daily_note_log: bool,
    pub cleanup_engine: String,
    /// Remove conservative filler words ("um", "uh") during cleanup. Default true.
    pub cleanup_remove_fillers: bool,
    /// Convert spoken punctuation commands ("period", "new line") during cleanup.
    /// Off by default: these phrases collide with ordinary words.
    pub cleanup_spoken_punctuation: bool,
    /// Apply the vocabulary store (Term/Acronym entries) as casing/replacement fixes
    /// during cleanup. Off by default to avoid surprising substitutions.
    pub cleanup_apply_vocabulary: bool,
    /// Apply only whole-utterance, deterministic voice editing commands.
    pub voice_commands_enabled: bool,
    /// User-authored snippets addressed by `insert snippet <name>`.
    pub voice_snippets: std::collections::BTreeMap<String, String>,
    /// Successful transcript history policy: `"recent"` or `"off"`.
    /// Recoverable failures are always retained until explicitly resolved.
    pub history_policy: String,
    pub auto_paste: bool,
    pub auto_paste_restore: bool,
    pub silence_timeout_ms: u64,
    pub max_utterance_secs: u64,
    /// Parsed so older configs still load. Dictation does not read it.
    pub destination_file: String,
    /// Parsed so older configs still load. Dictation does not read it.
    pub destination_command: String,
    pub model: String,
    pub shortcut_enabled: bool,
    pub shortcut: String,
    pub hotkey_enabled: bool,
    pub hotkey_keycode: i64,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct VaultConfig {
    pub enabled: bool,
    /// Root path of the markdown vault (e.g., ~/Documents/life)
    pub path: PathBuf,
    /// Subdirectory inside vault where meetings are placed (e.g., "areas/meetings")
    pub meetings_subdir: String,
    /// Sync strategy: "auto", "symlink", "copy", or "direct"
    pub strategy: String,
}

impl Default for DictationConfig {
    fn default() -> Self {
        Self {
            experience: Default::default(),
            backend: "auto".into(),
            transcribe_model: crate::transcribe_engine::DEFAULT_DICTATION_STREAM_MODEL_ID.into(),
            transcribe_stream_preset: crate::transcribe_engine::DEFAULT_DICTATION_STREAM_PRESET
                .into(),
            auto_engine_migrated: false,
            destination: "insert".into(),
            accumulate: true,
            daily_note_log: true,
            cleanup_engine: "rules".into(),
            cleanup_remove_fillers: true,
            cleanup_spoken_punctuation: false,
            cleanup_apply_vocabulary: false,
            voice_commands_enabled: true,
            voice_snippets: std::collections::BTreeMap::new(),
            history_policy: "recent".into(),
            auto_paste: false,
            auto_paste_restore: true,
            silence_timeout_ms: 2000,
            max_utterance_secs: 120,
            destination_file: String::new(),
            destination_command: String::new(),
            model: "base".into(),
            shortcut_enabled: false,
            shortcut: "CmdOrCtrl+Shift+Space".into(),
            hotkey_enabled: false,
            hotkey_keycode: 57, // Caps Lock
        }
    }
}

impl Default for VaultConfig {
    fn default() -> Self {
        Self {
            enabled: false,
            path: PathBuf::new(),
            meetings_subdir: "areas/meetings".into(),
            strategy: "auto".into(),
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct RecordingConfig {
    /// Transcribe completed native-call spans during capture. Default: true.
    /// Optional work is skipped when it cannot keep up; Stop never waits.
    pub transcript_checkpoints: bool,
    /// Seconds of continuous silence before sending a reminder notification.
    /// Set to 0 to disable. Default: 300 (5 minutes).
    pub silence_reminder_secs: u64,
    /// Audio level (0–100) below which audio is considered silence.
    /// The level comes from RMS energy of the mic input. Default: 3.
    pub silence_threshold: u32,
    /// Seconds of continuous silence before auto-stopping the recording.
    /// Set to 0 to disable. Default: 1800 (30 minutes).
    pub silence_auto_stop_secs: u64,
    /// Maximum recording duration in seconds. Auto-stops at this limit.
    /// Set to 0 to disable. Default: 28800 (8 hours).
    pub max_duration_secs: u64,
    /// Minimum free disk space (MB) before auto-stopping. Set to 0 to disable.
    /// Default: 500.
    pub min_disk_space_mb: u64,
    /// Audio input device name override. When set, Minutes uses this device
    /// instead of the system default. Use `minutes devices` to list available names.
    pub device: Option<String>,
    /// Explicit desktop meeting audio choice. None requires a first-use choice;
    /// CLI recording intent and sources remain independent of this preference.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub desktop_audio_source: Option<String>,
    /// Automatically infer call intent when a known call app is detected.
    /// Default: false. Process-based detection has high false-positive rates
    /// (e.g. Zoom running but not in a call). Users trigger call capture
    /// explicitly via the call detection banner instead.
    pub auto_call_intent: bool,
    /// Allow Minutes to start a call capture even when the selected input
    /// looks like a plain microphone rather than a system-audio route.
    pub allow_degraded_call_capture: bool,
    /// Selects CPAL loopback capture, the macOS Core Audio tap, or
    /// PocketStation application capture on Windows and Linux.
    pub capture_backend: String,
    /// Multi-source capture: explicit voice + call device names.
    /// When set, `device` is ignored. CLI `--source` flags override this.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub sources: Option<SourcesConfig>,
}

/// Multi-source capture configuration.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(default)]
pub struct SourcesConfig {
    /// Voice (microphone) device name, or "default" for system default.
    pub voice: Option<String>,
    /// Call audio device. PocketStation accepts an application name,
    /// application ID, or `pid:<process id>` here.
    pub call: Option<String>,
}

impl Default for RecordingConfig {
    fn default() -> Self {
        Self {
            transcript_checkpoints: true,
            silence_reminder_secs: 300,
            silence_threshold: 3,
            silence_auto_stop_secs: 1800,
            max_duration_secs: 28800,
            min_disk_space_mb: 500,
            device: None,
            desktop_audio_source: None,
            auto_call_intent: false,
            allow_degraded_call_capture: false,
            capture_backend: "cpal".into(),
            sources: None,
        }
    }
}

/// Knowledge base integration — Karpathy-style LLM wiki maintained from meeting data.
/// After each meeting, extract facts about people and decisions, update person profiles,
/// append to a chronological log, and maintain an index. Opt-in (disabled by default).
/// Voice Live: a push-to-talk spoken assistant over Minutes' memory (RFC 0007).
///
/// This is a cloud provider behind an explicit opt-in. The API key is never stored
/// in config; `api_key_env` names the environment variable that holds it. The
/// desktop app hydrates that variable from the Keychain at startup.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct VoiceLiveConfig {
    /// Master switch for the feature surfaces (CLI command, shortcut slot).
    pub enabled: bool,
    pub shortcut_enabled: bool,
    pub shortcut: String,
    /// Realtime provider. Phase 1 supports only "gemini".
    pub provider: String,
    /// Model id, e.g. "gemini-4-live" (unified fast + background thinking) or
    /// "gemini-3.8-live".
    pub model: String,
    /// Reasoning depth for Live models that support `thinkingConfig`:
    /// "minimal" (default on gemini-4-live for ~0.39s snap responses),
    /// or "low", "medium", "high" for native background reasoning.
    /// Ignored for `gemini-3.8-live`.
    pub thinking_level: String,
    /// Name of the environment variable holding the provider API key.
    pub api_key_env: String,
    /// BCP-47 language code pinned for transcription and speech ("en-US").
    pub language: String,
    /// Named Gemini voice. Empty leaves the provider's default unchanged.
    pub voice_name: String,
    /// Conversation persona: empty/default, or "morris" for restrained dry humor.
    pub persona: String,
    /// Explicit acknowledgement that microphone audio and tool results leave the device.
    pub allow_cloud: bool,
    /// How async tool results are delivered: "when_idle" (after the model finishes speaking) or "interrupt".
    pub tool_scheduling: String,
    /// Per-tool-result character budget so one transcript cannot fill the voice context.
    pub max_tool_chars: usize,
    /// How many known people to inject as spelling bias.
    pub known_people: usize,
    /// Expose knowledge-base search/read when `[knowledge].path` is set.
    pub brain_search: bool,
    /// Explicit opt-in to request-scoped Jev evaluation of bounded observed snippets/labels.
    pub jev_evaluation: bool,
    /// Expose a single on-request screen frame (phase 3).
    pub screen_on_request: bool,
    /// Explicit clipboard reads and copies, not continuous monitoring.
    pub clipboard: bool,
    /// Named-app selected-text reads and guarded text insertion.
    pub text_input: bool,
    /// Save and resume voice-created work history on explicit spoken request.
    pub work_memory: bool,
    /// Exact bundle identifiers allowed to receive text. Never shell/agent consoles.
    pub text_input_apps: Vec<String>,
    /// Write a markdown transcript of each session to ~/.minutes/voice-sessions/.
    pub log_sessions: bool,
    /// Cancel the speaker signal out of the microphone so open mic does not hear
    /// and interrupt the assistant. Uses the platform voice-processing unit on
    /// macOS; other platforms fall back to plain capture.
    pub echo_cancellation: bool,
    /// Reopen a session the provider ended, carrying its context forward.
    ///
    /// A Live session has a cap of roughly fifteen minutes. The provider offers
    /// a resumption handle before it closes, so a new socket can continue the
    /// same conversation instead of starting over with no memory of it.
    pub resume_sessions: bool,
    /// Let the model decide not to answer at all.
    ///
    /// Open mic otherwise treats everything it hears as addressed to it, so a
    /// half sentence to someone else, or noise a transcriber turns into words,
    /// becomes a prompt. With this on the provider stays quiet unless the
    /// speech was meant for it, which is the difference between something you
    /// talk to deliberately and something you can leave running.
    pub proactive_audio: bool,
    /// Provider speech-start sensitivity on open mic: "low" (default), "high", or "" for the provider default.
    pub speech_start_sensitivity: String,
    /// Provider speech-end sensitivity on open mic: "low" (default), "high", or "" for the provider default.
    pub speech_end_sensitivity: String,
    /// Expose the prep and brief artifacts written by the `/minutes-prep` and
    /// `/minutes-brief` skills under `~/.minutes/preps` and `~/.minutes/briefs`.
    pub prep_artifacts: bool,
    /// Expose upcoming calendar events. Follows `[calendar] enabled` as well.
    pub calendar: bool,
    /// Expose `ask_agent`, which relays a question to a local coding agent.
    ///
    /// Off by default. Only its answer travels onward, but the agent itself
    /// runs with whatever permissions it was configured with, and Minutes
    /// cannot constrain what it does once asked in the default CLI transport.
    /// `delegate_agent_args` controls that route; the opt-in Codex app-server
    /// transport enforces its separate read-only capability profile.
    pub ask_agent: bool,
    /// Opt in to bounded HTML generation and sandboxed local previews.
    /// The coding agent receives only the brief and optional prior prototype.
    pub html_prototypes: bool,
    /// Which agent CLI to relay to. Empty follows `[assistant] agent`, then the
    /// first agent CLI found on the machine.
    pub delegate_agent: String,
    /// "cli" (default), or opt-in "codex_app_server" for read-only Codex handoffs.
    /// The latter owns a stdio server per voice session and a fresh thread per review.
    pub delegate_transport: String,
    /// How long to wait for that agent before giving up.
    pub delegate_timeout_secs: u64,
    /// Launch flags for the relayed agent. Empty follows `[assistant] agent_args`.
    ///
    /// A relayed agent runs with no terminal, so it must not stop to ask for
    /// tool-use permission: nothing can answer, and the call burns its whole
    /// timeout looking like a hang. Give it whatever flags your agent needs to
    /// run non-interactively.
    pub delegate_agent_args: Vec<String>,
    /// Directory the relayed agent starts in. Empty uses the Minutes process
    /// directory, which for a desktop launch is not where any code lives.
    pub delegate_cwd: String,
    /// Let the assistant act on the desktop: open things, control playback,
    /// add a reminder. A fixed catalogue of verbs, never arbitrary script.
    pub desktop_control: bool,
    /// Also allow the verbs that leave the machine, such as sending a message
    /// or an email. Each one is confirmed out loud before it happens, and that
    /// gate is enforced in code rather than asked for in the prompt.
    pub desktop_outward: bool,
    /// Labs toy: let the assistant generate and play music steered by what it
    /// knows about a conversation. Off by default and deliberately separate
    /// from the memory features.
    pub music: bool,
    /// Music model id.
    pub music_model: String,
    /// Longest stretch to play, in seconds. 0 plays the whole piece.
    ///
    /// Music and speech share one output queue, which is what lets the echo
    /// canceller treat the music as reference audio so the microphone never
    /// hears it. The cost is that unprompted speech waits behind queued music.
    /// Talking flushes the queue, so anything the user starts is unaffected.
    pub music_max_secs: u64,
    /// Let the relayed agent change things: write files, open issues, call a
    /// service that writes. Off by default.
    ///
    /// The caller here is a cloud speech model deciding on its own when to
    /// relay, from audio it may have misheard, with nobody reviewing the
    /// request. RFC 0007 keeps phase 1 to a single write, `add_note`, for that
    /// reason. Turning this on is a deliberate widening of that boundary.
    pub delegate_writes: bool,
    /// MCP servers to launch for a voice session, so the assistant can reach
    /// tools Minutes does not implement. Secrets are never named here: a server
    /// inherits this process's environment and reads whatever variable it
    /// already expects.
    pub mcp_servers: Vec<McpServerConfig>,
    /// Pause between closing the screen tool call and sending the frame that
    /// answers it. Only spacing between two ordered messages; the frame is the
    /// turn the model answers, so this does not need to be long.
    pub screen_settle_ms: u64,
}

impl Default for VoiceLiveConfig {
    fn default() -> Self {
        Self {
            enabled: false,
            shortcut_enabled: false,
            shortcut: "CmdOrCtrl+Alt+Shift+V".into(),
            provider: "gemini".into(),
            model: "gemini-4-live".into(),
            thinking_level: "minimal".into(),
            api_key_env: "GEMINI_API_KEY".into(),
            language: "en-US".into(),
            allow_cloud: false,
            voice_name: String::new(),
            persona: String::new(),
            tool_scheduling: "when_idle".into(),
            max_tool_chars: 12_000,
            known_people: 200,
            brain_search: true,
            jev_evaluation: false,
            screen_on_request: false,
            clipboard: false,
            text_input: false,
            work_memory: false,
            text_input_apps: [
                "com.apple.TextEdit",
                "com.apple.Notes",
                "com.apple.mail",
                "com.apple.iWork.Pages",
                "com.apple.Safari",
                "com.google.Chrome",
                "org.mozilla.firefox",
                "com.microsoft.edgemac",
                "com.brave.Browser",
                "company.thebrowser.Browser",
                "md.obsidian",
                "notion.id",
            ]
            .into_iter()
            .map(str::to_owned)
            .collect(),
            log_sessions: true,
            echo_cancellation: true,
            resume_sessions: true,
            proactive_audio: false,
            speech_start_sensitivity: "low".into(),
            speech_end_sensitivity: "low".into(),
            prep_artifacts: true,
            calendar: true,
            ask_agent: false,
            html_prototypes: false,
            delegate_agent: String::new(),
            delegate_transport: "cli".into(),
            delegate_timeout_secs: 120,
            delegate_agent_args: Vec::new(),
            delegate_cwd: String::new(),
            delegate_writes: false,
            desktop_control: false,
            desktop_outward: false,
            music: false,
            music_model: "lyria-4".into(),
            music_max_secs: 0,
            mcp_servers: Vec::new(),
            screen_settle_ms: 150,
        }
    }
}

/// One MCP server launched for a voice session.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(default)]
pub struct McpServerConfig {
    /// Short name. It prefixes every tool this server offers, so keep it to
    /// letters, digits and underscores.
    pub name: String,
    /// Executable to launch, e.g. "npx".
    pub command: String,
    /// Arguments for it.
    pub args: Vec<String>,
    /// Only expose these tools. Empty means take what fits under `max_tools`.
    pub tools: Vec<String>,
    /// Cap on tools taken from this server. 0 uses the built-in default.
    pub max_tools: usize,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct KnowledgeConfig {
    /// Enable knowledge base updates after each meeting.
    pub enabled: bool,
    /// Root path of the knowledge base (e.g., ~/wiki or ~/Documents/life).
    pub path: PathBuf,
    /// Output adapter: "wiki" (flat markdown), "para" (PARA areas/people/), "obsidian" (wiki + [[links]]).
    pub adapter: String,
    /// Fact extraction engine: "agent" (shells out to agent_command), "ollama", "none" (structured data only).
    /// "none" extracts only from YAML frontmatter (decisions, action_items, entities) — no LLM call, zero hallucination risk.
    pub engine: String,
    /// Agent CLI to invoke for extraction. Default: "claude".
    pub agent_command: String,
    /// Chronological append-only log filename inside knowledge path.
    pub log_file: String,
    /// Content-oriented index filename inside knowledge path.
    pub index_file: String,
    /// Minimum confidence for facts to be written. "explicit" (safest), "strong", "inferred", "tentative".
    /// Facts below this threshold are logged but not written to person profiles.
    pub min_confidence: String,
}

impl Default for KnowledgeConfig {
    fn default() -> Self {
        Self {
            enabled: false,
            path: PathBuf::new(),
            adapter: "wiki".into(),
            engine: "none".into(),
            agent_command: "claude".into(),
            log_file: "log.md".into(),
            index_file: "index.md".into(),
            min_confidence: "strong".into(),
        }
    }
}

/// Hooks configuration — shell commands triggered by pipeline events.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(default)]
pub struct HooksConfig {
    /// Shell command to run after a recording is processed.
    /// The transcript file path is appended as the last argument.
    /// Example: "/path/to/script.sh" → executed as: /path/to/script.sh /path/to/meeting.md
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub post_record: Option<String>,
    /// Shell command to run after each delivered dictation. The dictation
    /// file path is appended as the last argument (empty when no file was
    /// written), and JSON with the text arrives on stdin.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub post_dictation: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct LiveTranscriptConfig {
    /// Opt-in bounded, text-free coverage diagnostics; never skips final ASR.
    pub coverage_shadow: bool,
    /// Standalone live transcript backend selection.
    ///
    /// - `"inherit"` (default): follow `transcription.engine`
    /// - `"whisper"`: force Whisper for standalone live transcript
    /// - `"parakeet"`: retain Parakeet intent; currently resolves to Whisper
    ///   because no secure private-audio process transport is available
    /// - `"apple-speech"`: retain Apple Speech intent; currently resolve to
    ///   Whisper while signed runtime acceptance remains incomplete
    pub backend: String,
    /// Whisper model to use for live transcription.
    ///
    /// Empty (the default) means `dictation.model`, NOT `transcription.model`,
    /// even though `backend` above defaults to `"inherit"`. Live transcription
    /// is real-time and wants a small fast model; batch transcription can
    /// afford a slower, more accurate one, so inheriting it would give anyone
    /// who chose a large batch model a live sidecar too slow to keep up.
    /// Set this explicitly to decouple the two (#756).
    pub model: String,
    /// Maximum utterance length in seconds before force-finalizing.
    pub max_utterance_secs: u64,
    /// Whether to save raw WAV alongside JSONL for post-meeting reprocessing.
    pub save_wav: bool,
    /// Whether normal and call recordings run the live transcript sidecar.
    ///
    /// The final transcript never comes from the sidecar: the pipeline
    /// re-transcribes the saved WAV after stop. Off, a recording only captures
    /// audio and live-text readers see an explicit disabled state. Standalone
    /// Live mode is unaffected.
    pub recording_sidecar: bool,
    /// What to do with a saved standalone live transcript when the session stops.
    pub promote_on_stop: LiveTranscriptPromoteOnStop,
    /// Whether the keyboard shortcut is enabled.
    pub shortcut_enabled: bool,
    /// The keyboard shortcut string (e.g., "CmdOrCtrl+Shift+L").
    pub shortcut: String,
    /// Enable opt-in live streaming speaker diarization via the external
    /// `minutes-diarize-sidecar` (NVIDIA Sortformer v2.1-LL, ~1.04 s lag).
    /// Off by default; fails open to unlabeled live lines if binary or model is absent.
    pub streaming_diarize: bool,
    /// Optional explicit path to a Sortformer ONNX model (auto-discovers
    /// `diar_streaming_sortformer_4spk-v2.1-ll-int8.onnx` / `-ll.onnx` under
    /// `diarization.model_path` when omitted).
    pub streaming_diarize_model: Option<PathBuf>,
    /// Optional explicit path to the `minutes-diarize-sidecar` binary.
    pub streaming_diarize_bin: Option<PathBuf>,
    /// Post-processing preset passed to `minutes-diarize-sidecar --config`
    /// (`"callhome"` default or `"dihard3"`).
    pub streaming_diarize_config: String,
}

impl Default for LiveTranscriptConfig {
    fn default() -> Self {
        Self {
            coverage_shadow: false,
            backend: LIVE_TRANSCRIPT_BACKEND_INHERIT.into(),
            model: String::new(), // empty = use dictation model
            max_utterance_secs: 30,
            save_wav: true,
            recording_sidecar: true,
            promote_on_stop: LiveTranscriptPromoteOnStop::Process,
            shortcut_enabled: false,
            shortcut: "CmdOrCtrl+Shift+L".into(),
            streaming_diarize: false,
            streaming_diarize_model: None,
            streaming_diarize_bin: None,
            streaming_diarize_config: "callhome".into(),
        }
    }
}

/// Stop-time handling for the fixed standalone live transcript scratch files.
#[derive(Debug, Clone, Copy, Default, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "lowercase")]
pub enum LiveTranscriptPromoteOnStop {
    /// Preserve the WAV/JSONL pair and run the normal meeting pipeline.
    #[default]
    Process,
    /// Preserve the WAV/JSONL pair without creating a meeting.
    Preserve,
    /// Leave the fixed scratch files in place (legacy, overwrite-prone behavior).
    Off,
}

pub const LIVE_TRANSCRIPT_BACKEND_INHERIT: &str = "inherit";
pub const VALID_LIVE_TRANSCRIPT_BACKENDS: &[&str] = &[
    LIVE_TRANSCRIPT_BACKEND_INHERIT,
    "whisper",
    "parakeet",
    "apple-speech",
];

impl Default for ScreenContextConfig {
    fn default() -> Self {
        Self {
            enabled: false,
            interval_secs: 30,
            keep_after_summary: false,
        }
    }
}

impl Default for AssistantConfig {
    fn default() -> Self {
        Self {
            agent: "claude".into(),
            agent_args: vec![],
        }
    }
}

/// Known desktop apps supported by automatic native recording. Browser sentinels
/// and unknown process names never gain automatic recording authority.
pub fn auto_record_app_id(name: &str) -> Option<&'static str> {
    match name.to_ascii_lowercase().as_str() {
        "msteams" | "microsoft teams" | "microsoft teams (work or school)" => Some("MSTeams"),
        "zoom.us" => Some("zoom.us"),
        _ => None,
    }
}

impl CallDetectionConfig {
    pub fn auto_record_enabled_for(&self, app: &str) -> bool {
        self.enabled
            && self.auto_record
            && auto_record_app_id(app).is_some_and(|id| {
                self.auto_record_apps
                    .iter()
                    .any(|allowed| auto_record_app_id(allowed) == Some(id))
            })
    }
}

impl Default for CallDetectionConfig {
    fn default() -> Self {
        Self {
            enabled: true,
            poll_interval_secs: 1,
            cooldown_minutes: 5,
            apps: vec!["zoom.us".into(), "Microsoft Teams".into(), "Webex".into()],
            auto_record: false,
            show_window_on_auto_record: true,
            auto_record_apps: vec!["MSTeams".into(), "zoom.us".into()],
            stop_when_call_ends: false,
            call_end_stop_countdown_secs: 30,
        }
    }
}

/// Deserialize the sidecar tri-state: bool `true`/`"on"` => forced on,
/// `"off"` => forced off, `"auto"` => auto, legacy bool `false` => auto (#295).
fn de_sidecar_tristate<'de, D>(deserializer: D) -> Result<Option<bool>, D::Error>
where
    D: serde::Deserializer<'de>,
{
    #[derive(Deserialize)]
    #[serde(untagged)]
    enum Raw {
        Bool(bool),
        Text(String),
    }
    match Option::<Raw>::deserialize(deserializer)? {
        None => Ok(None),
        Some(Raw::Bool(true)) => Ok(Some(true)),
        // Legacy serializer artifact: every pre-0.18.8 desktop save wrote
        // `parakeet_sidecar_enabled = false` while the key had no UI.
        Some(Raw::Bool(false)) => Ok(None),
        Some(Raw::Text(text)) => match text.trim().to_ascii_lowercase().as_str() {
            "" | "auto" => Ok(None),
            "on" | "true" => Ok(Some(true)),
            "off" | "false" => Ok(Some(false)),
            other => Err(serde::de::Error::custom(format!(
                "unknown parakeet_sidecar_enabled '{other}'. Valid: auto, on, off"
            ))),
        },
    }
}

/// Serialize the sidecar tri-state: forced on as bool `true` (matches docs),
/// forced off as the string `"off"` so it can never be mistaken for the
/// legacy serializer artifact. `None` is skipped entirely.
fn ser_sidecar_tristate<S>(value: &Option<bool>, serializer: S) -> Result<S::Ok, S::Error>
where
    S: serde::Serializer,
{
    match value {
        Some(true) => serializer.serialize_bool(true),
        Some(false) => serializer.serialize_str("off"),
        None => serializer.serialize_none(),
    }
}

// ── Defaults ─────────────────────────────────────────────────

fn home_dir() -> PathBuf {
    // Check env vars directly first — dirs::home_dir() on Windows uses
    // SHGetKnownFolderPath which ignores runtime env var changes, breaking
    // test isolation via with_temp_home().
    if let Some(home) = std::env::var_os("HOME") {
        return PathBuf::from(home);
    }
    #[cfg(windows)]
    if let Some(up) = std::env::var_os("USERPROFILE") {
        return PathBuf::from(up);
    }
    dirs::home_dir().unwrap_or_else(|| PathBuf::from("/tmp"))
}

fn minutes_dir() -> PathBuf {
    minutes_dir_from(std::env::var_os("MINUTES_DATA_DIR"), home_dir())
}

// A process-scoped native dogfood root keeps history, recovery audio and state
// away from the user's production data. Empty/relative paths cannot redirect it.
fn minutes_dir_from(override_dir: Option<OsString>, home: PathBuf) -> PathBuf {
    override_dir
        .map(PathBuf::from)
        .filter(|path| path.is_absolute())
        .unwrap_or_else(|| home.join(".minutes"))
}

fn config_base_dir_from(xdg_config_home: Option<OsString>, home: PathBuf) -> PathBuf {
    match xdg_config_home {
        Some(path) if !path.is_empty() => PathBuf::from(path),
        _ => home.join(".config"),
    }
}

fn config_base_dir() -> PathBuf {
    config_base_dir_from(std::env::var_os("XDG_CONFIG_HOME"), home_dir())
}

fn config_path_override(value: Option<OsString>, fallback: PathBuf) -> PathBuf {
    value
        .filter(|path| !path.is_empty())
        .map(PathBuf::from)
        .unwrap_or(fallback)
}

// Compare against the fields this build understands, not the raw document:
// unknown keys survive, while explicitly cleared known options are removed.
fn merge_config_tables(
    document: &mut dyn toml_edit::TableLike,
    previous: &dyn toml_edit::TableLike,
    updated: &dyn toml_edit::TableLike,
) {
    for (key, _) in previous.iter() {
        if !updated.contains_key(key) {
            document.remove(key);
        }
    }
    for (key, next) in updated.iter() {
        if let Some(existing) = document.get_mut(key) {
            if let (Some(target), Some(old), Some(new)) = (
                existing.as_table_like_mut(),
                previous.get(key).and_then(toml_edit::Item::as_table_like),
                next.as_table_like(),
            ) {
                merge_config_tables(target, old, new);
                continue;
            }
            // Unchanged values (including arrays) retain original formatting
            // and any forward-compatible fields inside their elements.
            if previous
                .get(key)
                .is_some_and(|old| old.to_string() == next.to_string())
            {
                continue;
            }
            let decor = existing.as_value().map(|value| value.decor().clone());
            *existing = next.clone();
            if let (Some(decor), Some(value)) = (decor, existing.as_value_mut()) {
                *value.decor_mut() = decor;
            }
        } else {
            document.insert(key, next.clone());
        }
    }
}

/// Dotted names of the keys whose values differ between two config tables,
/// using the same comparison as [`merge_config_tables`].
fn changed_config_keys(
    prefix: &str,
    previous: &dyn toml_edit::TableLike,
    updated: &dyn toml_edit::TableLike,
    changed: &mut Vec<String>,
) {
    let name = |key: &str| {
        if prefix.is_empty() {
            key.to_string()
        } else {
            format!("{prefix}.{key}")
        }
    };
    for (key, _) in previous.iter() {
        if !updated.contains_key(key) {
            changed.push(name(key));
        }
    }
    for (key, next) in updated.iter() {
        match previous.get(key) {
            Some(old) => {
                if let (Some(old), Some(new)) = (old.as_table_like(), next.as_table_like()) {
                    changed_config_keys(&name(key), old, new, changed);
                } else if old.to_string() != next.to_string() {
                    changed.push(name(key));
                }
            }
            None => changed.push(name(key)),
        }
    }
}

#[cfg(test)]
fn config_path_from(xdg_config_home: Option<OsString>, home: PathBuf) -> PathBuf {
    config_base_dir_from(xdg_config_home, home)
        .join("minutes")
        .join("config.toml")
}

impl Default for Config {
    fn default() -> Self {
        Self {
            output_dir: home_dir().join("meetings"),
            transcription: TranscriptionConfig::default(),
            diarization: DiarizationConfig::default(),
            summarization: SummarizationConfig::default(),
            copilot: CopilotConfig::default(),
            search: SearchConfig::default(),
            daily_notes: DailyNotesConfig::default(),
            security: SecurityConfig::default(),
            watch: WatchConfig::default(),
            assistant: AssistantConfig::default(),
            privacy: PrivacyConfig::default(),
            consent: ConsentConfig::default(),
            screen_context: ScreenContextConfig::default(),
            desktop_context: DesktopContextConfig::default(),
            calendar: CalendarConfig::default(),
            call_detection: CallDetectionConfig::default(),
            identity: IdentityConfig::default(),
            vault: VaultConfig::default(),
            dictation: DictationConfig::default(),
            voice: VoiceConfig::default(),
            voice_live: VoiceLiveConfig::default(),
            live_transcript: LiveTranscriptConfig::default(),
            recording: RecordingConfig::default(),
            retention: RetentionConfig::default(),
            hooks: HooksConfig::default(),
            knowledge: KnowledgeConfig::default(),
            palette: PaletteConfig::default(),
            global_hotkey: GlobalHotkeyConfig::default(),
            notifications: NotificationsConfig::default(),
            ui: UiConfig::default(),
            workspace: WorkspaceConfig::default(),
        }
    }
}

impl Default for TranscriptionConfig {
    fn default() -> Self {
        Self {
            engine: "auto".into(),
            openai_compatible_base_url: "http://localhost:8000/v1".into(),
            openai_compatible_model: "whisper-1".into(),
            openai_compatible_api_key_env: String::new(),
            openai_compatible_max_upload_bytes: 25_000_000,
            model: "small".into(),
            model_path: minutes_dir().join("models"),
            min_words: 3,
            cross_source_echo_suppression: true,
            language: None,
            vad_model: "silero-v6.2.0".into(),
            vad_engine: "whisper-silero".into(),
            noise_reduction: true,
            denoise_engine: "auto".into(),
            target_speaker_extraction: false,
            compressed_decode_fallback: true,
            whisper_threads: None,
            parakeet_binary: "parakeet".into(),
            parakeet_model: "tdt-600m".into(),
            sherpa_model_dir: String::new(),
            transcribe_model: default_transcribe_model(),
            transcribe_backend: default_transcribe_backend(),
            tinyasr_pack: default_tinyasr_pack(),
            parakeet_boost_limit: 0,
            parakeet_boost_score: 2.0,
            // Reserved for a future supported GPU transport. Current Linux
            // Parakeet dispatch never forwards --fp16, and macOS Parakeet is
            // safety-gated off until it can receive sealed audio directly.
            parakeet_fp16: false,
            parakeet_sidecar_enabled: None,
            parakeet_fp16_blacklist_reset: false,
            parakeet_vocab: "tdt-600m.tokenizer.vocab".into(),
            partial_max_secs: 30,
            name_correction: NameCorrectionMode::Off,
            apple_speech_shadow: false,
        }
    }
}

impl Default for DiarizationConfig {
    fn default() -> Self {
        Self {
            engine: "auto".into(),
            model_path: minutes_dir().join("models").join("diarization"),
            model: "legacy".into(),
            threshold: 0.4,
            embedding_model: "cam++".into(),
            stem_correlation_threshold: 0.85,
        }
    }
}

impl Default for SummarizationConfig {
    fn default() -> Self {
        Self {
            engine: "none".into(),
            agent_command: "claude".into(),
            agent_timeout_secs: 300,
            http_timeout_secs: 120,
            speaker_mapping_timeout_secs: 30,
            chunk_max_tokens: 4000,
            ollama_url: "http://localhost:11434".into(),
            ollama_model: "llama3.2".into(),
            ollama_threads: None,
            openai_compatible_base_url: "http://localhost:11434/v1".into(),
            openai_compatible_model: "llama3.2".into(),
            openai_compatible_api_key_env: String::new(),
            mistral_model: "mistral-large-latest".into(),
            language: "auto".into(),
        }
    }
}

impl Default for CopilotConfig {
    fn default() -> Self {
        Self {
            enabled: false,
            surface: "tui".into(),
            mode: "generic".into(),
            fast_provider: "auto-local".into(),
            fast_model: DEFAULT_COPILOT_MODEL.into(),
            allow_cloud: false,
            meeting_goal: None,
            arming_behavior: CopilotArmingBehavior::AskEachMeeting,
            critical_notifications_only: true,
            onboarding_seen: false,
            nudge_ttl_ms: 12_000,
            target_latency_ms: 5_000,
            history_grounding: true,
            live_partials: true,
            partial_debounce_ms: 250,
            depth_refresh_secs: 60,
            grounding_refresh_secs: 15,
        }
    }
}

impl Default for SearchConfig {
    fn default() -> Self {
        Self {
            engine: "builtin".into(),
            qmd_collection: None,
            semantic: false,
        }
    }
}

impl Default for DailyNotesConfig {
    fn default() -> Self {
        Self {
            enabled: false,
            path: home_dir().join("meetings").join("daily"),
        }
    }
}

// SecurityConfig::default() derives empty vec for allowed_audio_dirs.
// Empty = allow all paths (permissive default for local CLI use).
// Set explicitly in config.toml for MCP/networked use:
//   allowed_audio_dirs = ["~/.minutes/inbox", "~/meetings"]

impl Default for WatchConfig {
    fn default() -> Self {
        Self {
            paths: vec![minutes_dir().join("inbox")],
            extensions: vec![
                "m4a".into(),
                "wav".into(),
                "mp3".into(),
                "ogg".into(),
                "webm".into(),
            ],
            r#type: "memo".into(),
            diarize: false,
            delete_source: false,
            settle_delay_ms: 2000,
            dictation_threshold_secs: 120,
        }
    }
}

// ── Loading ──────────────────────────────────────────────────

impl Config {
    /// Disclosure shown at recording start, including the selected upload host.
    pub fn recording_disclosure(&self) -> String {
        if crate::transcribe::effective_transcription_engine(self) == "openai-compatible" {
            let notice = crate::transcribe::remote_transcription_notice(self);
            if self.consent.disclosure_script == ConsentConfig::default().disclosure_script {
                return format!("Heads up: I'm using Minutes for my notes. {notice} Let me know if you'd prefer I didn't.");
            }
            return format!("{notice} {}", self.consent.disclosure_script);
        }
        self.consent.disclosure_script.clone()
    }

    /// Effective backend for the standalone live transcript path.
    ///
    /// `live_transcript.backend = "inherit"` follows an explicit
    /// `transcription.engine`, except that the batch-only `"auto"` and
    /// `"openai-compatible"` settings resolve to Whisper for live transcription. The legacy
    /// `transcription.engine = "apple-speech"` case is retained here because
    /// older configs used it to express the standalone-live-only experiment.
    pub fn effective_live_transcript_backend(&self) -> &str {
        let backend = self.live_transcript.backend.trim();
        // Case-insensitive: engine/backend matching is case-insensitive
        // everywhere else, so a hand-edited "Inherit" must not be mistaken for
        // an (unsupported) explicit backend and downgraded (#395).
        if backend.is_empty() || backend.eq_ignore_ascii_case(LIVE_TRANSCRIPT_BACKEND_INHERIT) {
            if self
                .transcription
                .engine
                .eq_ignore_ascii_case("apple-speech")
            {
                "apple-speech"
            } else if self.transcription.engine.eq_ignore_ascii_case("auto")
                || self
                    .transcription
                    .engine
                    .eq_ignore_ascii_case("openai-compatible")
                || self.transcription.engine.eq_ignore_ascii_case("transcribe")
            {
                "whisper"
            } else {
                &self.transcription.engine
            }
        } else {
            &self.live_transcript.backend
        }
    }

    pub fn standalone_live_backend_setting(&self) -> &str {
        let backend = self.live_transcript.backend.trim();
        if backend.is_empty() {
            LIVE_TRANSCRIPT_BACKEND_INHERIT
        } else {
            &self.live_transcript.backend
        }
    }

    /// Standard config file location, or a process-scoped dogfood override.
    pub fn config_path() -> PathBuf {
        config_path_override(
            std::env::var_os("MINUTES_CONFIG_PATH"),
            config_base_dir().join("minutes").join("config.toml"),
        )
    }

    /// Load config from file, falling back to defaults.
    /// If the config file doesn't exist, returns defaults silently.
    /// If the config file exists but is invalid, logs a warning and returns defaults.
    pub fn load() -> Self {
        let path = Self::config_path();
        Self::load_from(&path)
    }

    /// Load the authoritative config without treating an unreadable or
    /// malformed existing file as an empty/default policy. Security-sensitive
    /// bridges use this before reading persistent derivatives so a syntax
    /// error cannot silently disable enforcement while another parser still
    /// recovers a knowledge path from the same bytes.
    pub fn load_strict() -> Result<Self, String> {
        Self::load_strict_from(&Self::config_path())
    }

    pub fn load_strict_from(path: &Path) -> Result<Self, String> {
        let contents = match std::fs::read_to_string(path) {
            Ok(contents) => contents,
            Err(error)
                if error.kind() == std::io::ErrorKind::NotFound
                    && matches!(std::fs::symlink_metadata(path), Err(ref metadata_error)
                    if metadata_error.kind() == std::io::ErrorKind::NotFound) =>
            {
                return Ok(Self::default());
            }
            Err(error) => {
                return Err(format!(
                    "Minutes config could not be read safely ({:?}).",
                    error.kind()
                ))
            }
        };
        let mut config: Self = toml::from_str(&contents).map_err(|error| {
            // TOML's Display includes source excerpts, which may contain secrets.
            // Expose only the location; the original bytes stay on disk.
            let location = error
                .span()
                .map(|span| {
                    let prefix = contents.get(..span.start).unwrap_or("");
                    let line = prefix.bytes().filter(|byte| *byte == b'\n').count() + 1;
                    let column = prefix.rsplit('\n').next().unwrap_or("").chars().count() + 1;
                    format!(" at line {line}, column {column}")
                })
                .unwrap_or_default();
            format!("Minutes config exists but is malformed{location}.")
        })?;
        apply_raw_toml_compat(&mut config, inspect_raw_toml_compat(&contents));
        Ok(config)
    }

    /// Load the config file with first-run and upgrade migrations applied.
    ///
    /// This is the entry point the Tauri desktop app uses at startup. The
    /// CLI and non-app consumers can continue to use [`Self::load`] if they
    /// do not need migration side effects.
    ///
    /// Currently runs:
    /// - **Palette section persistence**: if the config file exists but
    ///   has no `[palette]` section, write the section out at its default
    ///   values so the user has a discoverable surface for the new
    ///   command palette. The compiled defaults enable the shortcut on
    ///   both fresh installs and upgrades. The Tauri desktop app fires a
    ///   one-shot system notification on the first launch that registers
    ///   the new shortcut so VS Code / JetBrains / Firefox users who
    ///   already have `⌘⇧K` bound aren't silently hijacked — they're
    ///   informed and can disable the shortcut from the settings UI in
    ///   one click.
    ///
    /// Note: an earlier draft of this migration force-disabled the
    /// shortcut on upgrade. That made the feature undiscoverable
    /// because the only way to enable it was to hand-edit `config.toml`,
    /// which (per dogfood feedback) nobody does. The current design
    /// prefers discoverability + a visible escape hatch over silent
    /// caution. The first-run notification + the settings UI panel are
    /// the consent mechanism, not opt-in defaults.
    ///
    /// Fresh installs (file does not exist) skip every migration and
    /// take the compiled defaults verbatim — the desktop app will
    /// create the config later via `cmd_set_setting` if the user
    /// changes anything.
    pub fn load_with_migrations() -> Self {
        // Retire durable search/graph projections from versions that predate
        // process-private policy views. Answer-time graph/search boundaries
        // repeat this check and fail closed; startup cleanup is deliberately
        // best-effort so an unsafe legacy entry cannot brick recording.
        if let Err(error) = crate::policy_fs::retire_legacy_policy_caches() {
            tracing::warn!(
                error = %error,
                "legacy policy caches could not be retired at desktop startup"
            );
        }
        let path = Self::config_path();
        Self::load_with_migrations_from(&path)
    }

    /// Testable form of [`Self::load_with_migrations`]. Reads from
    /// `path`, runs migrations, and writes the migrated config back if
    /// it changed.
    pub fn load_with_migrations_from(path: &Path) -> Self {
        let file_existed = path.exists();
        let raw_toml = if file_existed {
            std::fs::read_to_string(path).ok()
        } else {
            None
        };
        let raw_compat = raw_toml
            .as_deref()
            .map(inspect_raw_toml_compat)
            .unwrap_or_default();

        let mut config = match Self::load_strict_from(path) {
            Ok(config) => config,
            Err(error) => {
                tracing::warn!(%error, path = %path.display(), "Using defaults; skipping config migrations");
                return Self::default();
            }
        };
        let mut migrated_toml: Option<String> = None;

        // Apple Speech migration: older configs overloaded
        // `transcription.engine = "apple-speech"` to mean "standalone live
        // transcript should try Apple Speech". That was always a product/model
        // mismatch because batch and recording-sidecar flows never actually
        // used Apple Speech. Normalize those existing configs to:
        //
        //   [transcription]
        //   engine = "whisper"
        //
        //   [live_transcript]
        //   backend = "apple-speech"
        //
        // We intentionally persist the migrated config back to disk so the
        // desktop app stops carrying the old overload forward after the first
        // upgraded launch.
        if file_existed
            && config
                .transcription
                .engine
                .eq_ignore_ascii_case("apple-speech")
            && raw_toml.as_deref().is_some_and(|raw| {
                !raw_toml_has_setting_in_section(raw, "live_transcript", "backend")
            })
        {
            config.transcription.engine = "whisper".into();
            config.live_transcript.backend = "apple-speech".into();
            migrated_toml = toml::to_string_pretty(&config).ok();
            tracing::info!(
                "live transcript backend migration: moved legacy apple-speech engine setting into [live_transcript].backend at {}",
                path.display()
            );
        }

        // Summarization upgrade safety:
        //
        // 1. Preserve the historical `"auto"` engine for existing sparse
        //    configs that never wrote `[summarization].engine`. This stays
        //    in-memory so we do not force-rewrite otherwise healthy files and
        //    drop comments / unknown keys just to preserve legacy behavior.
        // 2. Clear the desktop-only key env marker out of shared config files.
        if file_existed {
            if raw_compat.preserve_legacy_auto_summarization {
                tracing::info!(
                    "summarization migration: preserving legacy auto engine for sparse config at {}",
                    path.display()
                );
            }

            if raw_compat.clear_desktop_openai_compatible_env_marker {
                tracing::info!(
                    "summarization migration: clearing desktop-only key env marker from shared config at {}",
                    path.display()
                );
                migrated_toml = toml::to_string_pretty(&config).ok();
            }
        }

        // Palette section persistence: if the config file exists but
        // has no `[palette]` section, write the default section out
        // verbatim. We do NOT flip `shortcut_enabled` away from its
        // default — see the doc comment on `load_with_migrations` for
        // why opt-in-on-upgrade is the wrong default.
        //
        // The point of this branch is to make the section visible in
        // the user's `config.toml` so they can find it next time they
        // open the file, AND to give the desktop app's first-run
        // notification logic a stable place to know "the user has now
        // seen this section persisted." `toml::from_str` silently
        // fills missing sections with `Default`, so the parsed struct
        // alone cannot distinguish "user opted out" from "field never
        // seen" — only a text check on the raw TOML can.
        if file_existed && migrated_toml.is_none() {
            if let Some(raw) = raw_toml.as_deref() {
                if !raw_toml_has_section(raw, "palette") {
                    migrated_toml = Some(append_palette_section(raw, &config.palette));
                    tracing::info!(
                        "palette migration: persisting [palette] section in existing config at {}",
                        path.display()
                    );
                }
            }
        }

        // Dictation engine default: "whisper" was the compiled default and the
        // only value the desktop app could write until it gained a dictation
        // engine control, so a saved "whisper" almost never records a choice.
        // Move it to "auto" once (Parakeet v3 where it is installed and the
        // language fits, Whisper otherwise) and persist a marker, so a later
        // deliberate choice of Whisper is never flipped back. A text edit on
        // top of any earlier migration keeps comments and unknown keys.
        if file_existed && !config.dictation.auto_engine_migrated {
            if let Some(base) = migrated_toml.clone().or_else(|| raw_toml.clone()) {
                if let Some((edited, moved)) = migrate_dictation_auto_engine(&base) {
                    if moved {
                        config.dictation.backend = "auto".into();
                        tracing::info!(
                            "dictation engine migration: moved the old whisper default to auto at {}",
                            path.display()
                        );
                    }
                    config.dictation.auto_engine_migrated = true;
                    migrated_toml = Some(edited);
                }
            }
        }

        if let Some(migrated_toml) = migrated_toml {
            if let Err(e) = std::fs::write(path, migrated_toml) {
                tracing::warn!(
                    "failed to persist config migration to {}: {}",
                    path.display(),
                    e
                );
            }
        }

        config
    }

    /// Load config from a specific path. Used for testing and by
    /// [`Self::load_with_migrations_from`].
    pub fn load_from(path: &Path) -> Self {
        match Self::load_strict_from(path) {
            Ok(config) => config,
            Err(error) => {
                tracing::warn!(
                    "could not safely load config at {}: {}. Using defaults.",
                    path.display(),
                    error
                );
                Self::default()
            }
        }
    }

    /// Save config to the standard config file location.
    /// Creates the config directory and file if they don't exist.
    #[track_caller]
    pub fn save(&self) -> std::io::Result<()> {
        let path = Self::config_path();
        Self::save_to(self, &path)
    }

    /// Save config to a specific path.
    ///
    /// Each save that changes the file logs the caller, the process and the
    /// names of the changed keys (never their values, which can be secrets),
    /// so an unexpected write can be traced to its writer.
    #[track_caller]
    pub fn save_to(&self, path: &Path) -> std::io::Result<()> {
        let caller = std::panic::Location::caller();
        let mut changed = Vec::new();
        let contents = toml::to_string_pretty(self)
            .map_err(|e| std::io::Error::other(format!("TOML serialize: {}", e)))?;
        let invalid = || {
            std::io::Error::new(
                std::io::ErrorKind::InvalidData,
                "Minutes config could not be saved safely; existing file was left untouched.",
            )
        };
        let original = match std::fs::symlink_metadata(path) {
            Ok(metadata) if metadata.is_file() => Some(std::fs::read_to_string(path)?),
            Ok(_) => return Err(invalid()),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => None,
            Err(error) => return Err(error),
        };
        let contents = if let Some(raw) = &original {
            let mut previous: Self = toml::from_str(raw).map_err(|_| invalid())?;
            apply_raw_toml_compat(&mut previous, inspect_raw_toml_compat(raw));
            let previous = toml::to_string_pretty(&previous)
                .map_err(|_| invalid())?
                .parse::<toml_edit::DocumentMut>()
                .map_err(|_| invalid())?;
            let updated = contents
                .parse::<toml_edit::DocumentMut>()
                .map_err(|_| invalid())?;
            let mut document = raw
                .parse::<toml_edit::DocumentMut>()
                .map_err(|_| invalid())?;
            merge_config_tables(
                document.as_table_mut(),
                previous.as_table(),
                updated.as_table(),
            );
            changed_config_keys("", previous.as_table(), updated.as_table(), &mut changed);
            document.to_string()
        } else {
            changed.push("(new file)".to_string());
            contents
        };
        let parent = path
            .parent()
            .filter(|p| !p.as_os_str().is_empty())
            .unwrap_or(Path::new("."));
        std::fs::create_dir_all(parent)?;
        let mut temporary = tempfile::NamedTempFile::new_in(parent)?;
        std::io::Write::write_all(&mut temporary, contents.as_bytes())?;
        temporary.as_file().sync_all()?;
        // Detect another writer during preparation instead of knowingly
        // replacing settings that arrived after our snapshot.
        let current = match std::fs::read_to_string(path) {
            Ok(raw) => Some(raw),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => None,
            Err(error) => return Err(error),
        };
        if current != original {
            return Err(std::io::Error::new(
                std::io::ErrorKind::WouldBlock,
                "Minutes config changed during save; reload before retrying.",
            ));
        }
        temporary.persist(path).map_err(|error| error.error)?;
        if changed.is_empty() {
            tracing::debug!(path = %path.display(), caller = %caller, "config saved unchanged");
        } else {
            // The desktop app installs no tracing subscriber, so this goes to
            // the JSON log as well. HOME and the override show which config a
            // process believed it was using.
            let env = |name: &str| std::env::var_os(name).map(|v| v.to_string_lossy().into_owned());
            crate::logging::log_step(
                "config_save",
                &path.display().to_string(),
                0,
                serde_json::json!({
                    "caller": caller.to_string(),
                    "pid": std::process::id(),
                    "exe": std::env::current_exe().map(|exe| exe.display().to_string()).ok(),
                    "home": env("HOME"),
                    "config_override": env("MINUTES_CONFIG_PATH"),
                    "changed": changed,
                }),
            );
            tracing::info!(path = %path.display(), caller = %caller, changed = %changed.join(", "), "config saved");
        }
        Ok(())
    }

    /// Create or update one string setting without rewriting the rest of the
    /// user's TOML. Setup commands use this instead of serializing the full
    /// [`Config`], which would discard comments and unknown forward-compatible
    /// keys from a hand-edited file.
    ///
    /// An existing config must first pass the same strict parse used by the
    /// privacy-sensitive bridges. A malformed file is left byte-for-byte
    /// untouched rather than being replaced with defaults.
    pub fn upsert_string_setting_at(
        path: &Path,
        section: &str,
        key: &str,
        value: &str,
    ) -> std::io::Result<()> {
        let mut document = if path.exists() {
            let raw = std::fs::read_to_string(path)?;
            Self::load_strict_from(path)
                .map_err(|error| std::io::Error::new(std::io::ErrorKind::InvalidData, error))?;
            raw.parse::<toml_edit::DocumentMut>().map_err(|error| {
                std::io::Error::new(
                    std::io::ErrorKind::InvalidData,
                    format!("Minutes config could not be edited safely: {error}"),
                )
            })?
        } else {
            toml_edit::DocumentMut::new()
        };

        let item = document
            .entry(section)
            .or_insert(toml_edit::Item::Table(toml_edit::Table::new()));
        let table = item.as_table_mut().ok_or_else(|| {
            std::io::Error::new(
                std::io::ErrorKind::InvalidData,
                format!("Minutes config [{section}] value is not a table."),
            )
        })?;
        let existing_decor = table
            .get(key)
            .and_then(toml_edit::Item::as_value)
            .map(|value| value.decor().clone());
        let mut replacement = toml_edit::value(value);
        if let (Some(decor), Some(replacement_value)) = (existing_decor, replacement.as_value_mut())
        {
            *replacement_value.decor_mut() = decor;
        }
        table.insert(key, replacement);

        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent)?;
        }
        std::fs::write(path, document.to_string())?;
        tracing::info!(path = %path.display(), section, key, "config setting saved");
        Ok(())
    }

    /// Ensure required directories exist.
    pub fn ensure_dirs(&self) -> std::io::Result<()> {
        std::fs::create_dir_all(&self.output_dir)?;
        std::fs::create_dir_all(self.output_dir.join("memos"))?;
        if self.daily_notes.enabled {
            std::fs::create_dir_all(&self.daily_notes.path)?;
        }
        std::fs::create_dir_all(minutes_dir())?;
        std::fs::create_dir_all(minutes_dir().join("inbox"))?;
        std::fs::create_dir_all(minutes_dir().join("inbox").join("processed"))?;
        std::fs::create_dir_all(minutes_dir().join("inbox").join("failed"))?;
        std::fs::create_dir_all(minutes_dir().join("logs"))?;

        // Block macOS Spotlight from indexing sensitive transcript data
        for dir in [&self.output_dir, &minutes_dir()] {
            let marker = dir.join(".metadata_never_index");
            if !marker.exists() {
                std::fs::write(&marker, "").ok();
            }
        }

        Ok(())
    }

    /// Path to the minutes state directory (~/.minutes/).
    pub fn minutes_dir() -> PathBuf {
        minutes_dir()
    }
}

#[derive(Debug, Clone, Copy, Default)]
struct RawTomlCompat {
    preserve_legacy_auto_summarization: bool,
    clear_desktop_openai_compatible_env_marker: bool,
}

fn inspect_raw_toml_compat(raw: &str) -> RawTomlCompat {
    RawTomlCompat {
        preserve_legacy_auto_summarization: !raw_toml_has_setting_in_section(
            raw,
            "summarization",
            "engine",
        ),
        clear_desktop_openai_compatible_env_marker: raw_toml_setting_equals_in_section(
            raw,
            "summarization",
            "openai_compatible_api_key_env",
            OPENAI_COMPATIBLE_DESKTOP_API_KEY_ENV,
        ),
    }
}

fn apply_raw_toml_compat(config: &mut Config, compat: RawTomlCompat) {
    if compat.preserve_legacy_auto_summarization {
        config.summarization.engine = "auto".into();
    }
    if compat.clear_desktop_openai_compatible_env_marker {
        config.summarization.openai_compatible_api_key_env.clear();
    }
}

pub fn openai_compatible_base_url_is_local(base_url: &str) -> bool {
    let trimmed = base_url.trim();
    if trimmed.is_empty() {
        return false;
    }

    let without_scheme = trimmed
        .split_once("://")
        .map(|(_, rest)| rest)
        .unwrap_or(trimmed);
    let authority = without_scheme.split('/').next().unwrap_or(without_scheme);
    let host_port = authority.rsplit('@').next().unwrap_or(authority);
    let host = if let Some(stripped) = host_port.strip_prefix('[') {
        stripped.split(']').next().unwrap_or(stripped)
    } else {
        host_port.split(':').next().unwrap_or(host_port)
    };
    matches!(
        host.to_ascii_lowercase().as_str(),
        "localhost" | "127.0.0.1" | "0.0.0.0" | "::1"
    )
}
/// Return `true` iff the raw TOML text contains a top-level `[section]`
/// header. This is a deliberately primitive text check — we cannot use
/// `toml::from_str` to answer this question because serde's `#[serde(default)]`
/// silently fills missing sections with their default values, so a parsed
/// struct never tells you whether a key was present in the file.
///
/// The check:
/// - Ignores leading whitespace
/// - Skips lines that start with `#` (comments)
/// - Does not try to understand inline tables, dotted keys, or array tables
///   like `[[section]]` — those are not how Minutes writes its config, and
///   `toml::to_string_pretty` always emits bare `[section]` headers for the
///   sections we own
fn raw_toml_has_section(raw: &str, section: &str) -> bool {
    let target = format!("[{}]", section);
    for line in raw.lines() {
        let trimmed = line.trim();
        if trimmed.starts_with('#') {
            continue;
        }
        if trimmed == target {
            return true;
        }
    }
    false
}

fn raw_toml_has_setting_in_section(raw: &str, section: &str, key: &str) -> bool {
    let target = format!("[{}]", section);
    let key_prefix = format!("{} =", key);
    let mut in_section = false;
    for line in raw.lines() {
        let trimmed = line.trim();
        if trimmed.starts_with('#') {
            continue;
        }
        if trimmed.starts_with('[') {
            in_section = trimmed == target;
            continue;
        }
        if in_section && trimmed.starts_with(&key_prefix) {
            return true;
        }
    }
    false
}

fn raw_toml_setting_equals_in_section(raw: &str, section: &str, key: &str, expected: &str) -> bool {
    let target = format!("[{}]", section);
    let key_prefix = format!("{} =", key);
    let expected_value = toml::Value::String(expected.to_string()).to_string();
    let mut in_section = false;
    for line in raw.lines() {
        let trimmed = line.trim();
        if trimmed.starts_with('#') {
            continue;
        }
        if trimmed.starts_with('[') {
            in_section = trimmed == target;
            continue;
        }
        if in_section && trimmed.starts_with(&key_prefix) {
            return trimmed[key_prefix.len()..].trim() == expected_value;
        }
    }
    false
}

fn append_palette_section(raw: &str, palette: &PaletteConfig) -> String {
    let mut output = raw.trim_end_matches('\n').to_string();
    if !output.is_empty() {
        output.push_str("\n\n");
    }
    output.push_str("[palette]\n");
    output.push_str(&format!(
        "shortcut_enabled = {}\n",
        palette.shortcut_enabled
    ));
    output.push_str(&format!(
        "shortcut = {}\n",
        toml::Value::String(palette.shortcut.clone())
    ));
    output
}

/// Text edit behind the one-time dictation engine migration. Within
/// `[dictation]`, turns `backend = "whisper"` into `backend = "auto"` and sets
/// `auto_engine_migrated = true`; appends a minimal `[dictation]` section when
/// there is none. Returns the edited text and whether the backend moved, or
/// `None` when the marker is already set.
fn migrate_dictation_auto_engine(raw: &str) -> Option<(String, bool)> {
    let mut lines: Vec<String> = raw.lines().map(str::to_string).collect();
    let is_header = |line: &str| line.trim_start().starts_with('[');
    let Some(start) = lines.iter().position(|line| line.trim() == "[dictation]") else {
        let mut edited = raw.to_string();
        if !edited.is_empty() && !edited.ends_with('\n') {
            edited.push('\n');
        }
        edited.push_str("\n[dictation]\nauto_engine_migrated = true\n");
        return Some((edited, false));
    };
    let end = lines[start + 1..]
        .iter()
        .position(|line| is_header(line))
        .map_or(lines.len(), |offset| start + 1 + offset);
    let key_of = |line: &str| line.split('=').next().map(|key| key.trim().to_string());
    let value_of = |line: &str| {
        line.split_once('=')
            .map(|(_, value)| value.split('#').next().unwrap_or("").trim().to_string())
    };
    let mut flag_line = None;
    let mut moved = false;
    for (index, line) in lines.iter_mut().enumerate().take(end).skip(start + 1) {
        match key_of(line).as_deref() {
            Some("auto_engine_migrated") => {
                if value_of(line).as_deref() == Some("true") {
                    return None;
                }
                flag_line = Some(index);
            }
            Some("backend") if value_of(line).as_deref() == Some("\"whisper\"") => {
                *line = "backend = \"auto\"".to_string();
                moved = true;
            }
            _ => {}
        }
    }
    match flag_line {
        Some(index) => lines[index] = "auto_engine_migrated = true".to_string(),
        None => lines.insert(start + 1, "auto_engine_migrated = true".to_string()),
    }
    let mut edited = lines.join("\n");
    if raw.ends_with('\n') {
        edited.push('\n');
    }
    Some((edited, moved))
}

#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::TempDir;

    #[test]
    fn save_audit_names_only_the_keys_that_changed() {
        let before = Config::default();
        let mut after = before.clone();
        after.transcription.model = "large-v3".into();
        after.privacy.hide_from_screen_share = !before.privacy.hide_from_screen_share;
        let table = |config: &Config| {
            toml::to_string_pretty(config)
                .unwrap()
                .parse::<toml_edit::DocumentMut>()
                .unwrap()
        };
        let mut changed = Vec::new();
        changed_config_keys(
            "",
            table(&before).as_table(),
            table(&after).as_table(),
            &mut changed,
        );
        changed.sort();
        assert_eq!(
            changed,
            ["privacy.hide_from_screen_share", "transcription.model"]
        );
    }

    #[test]
    fn voice_privacy_defaults_are_biometric_safe() {
        let v = VoiceConfig::default();
        // Enrollment-from-history needs local sidecars; kept on by default.
        assert!(v.store_meeting_embeddings);
        // Everything biometric-sensitive is off until the user opts in.
        assert!(!v.passive_candidate_capture);
        assert!(!v.restricted_meetings_eligible);
        assert!(!v.retain_non_self_embeddings);
        assert_eq!(v.candidate_retention_days, 30);
    }

    #[test]
    fn cross_source_echo_suppression_defaults_on_and_round_trips_off() {
        let default: Config = toml::from_str("[transcription]\n").unwrap();
        assert!(default.transcription.cross_source_echo_suppression);
        let off: Config =
            toml::from_str("[transcription]\ncross_source_echo_suppression = false\n").unwrap();
        assert!(!off.transcription.cross_source_echo_suppression);
        let serialized = toml::to_string(&off).unwrap();
        let reloaded: Config = toml::from_str(&serialized).unwrap();
        assert!(!reloaded.transcription.cross_source_echo_suppression);
        assert!(
            toml::from_str::<Config>("[transcription]\ncross_source_echo_suppression = 1\n")
                .is_err()
        );
    }

    #[test]
    fn default_config_is_valid() {
        let config = Config::default();
        assert_eq!(config.transcription.engine, "auto");
        assert_eq!(
            config.live_transcript.backend,
            LIVE_TRANSCRIPT_BACKEND_INHERIT
        );
        assert_eq!(config.transcription.model, "small");
        assert_eq!(config.transcription.min_words, 3);
        // The recording sidecar's default VAD engine is whisper-Silero.
        // ort-Silero was the default from May to September 2026, but no
        // shipped build carried the `vad-ort` feature or the ONNX, so every
        // session silently fell through to whisper-Silero. Pinning the
        // string here means a future flip has to be deliberate and come
        // with the build and setup changes that make it real.
        assert_eq!(config.transcription.vad_engine, "whisper-silero");
        assert_eq!(config.transcription.vad_model, "silero-v6.2.0");
        assert_eq!(config.transcription.parakeet_binary, "parakeet");
        assert_eq!(config.transcription.parakeet_model, "tdt-600m");
        assert_eq!(config.transcription.parakeet_boost_limit, 0);
        assert_eq!(config.transcription.parakeet_boost_score, 2.0);
        assert!(!config.transcription.parakeet_fp16);
        assert!(config.transcription.parakeet_sidecar_enabled.is_none());
        assert_eq!(
            config.transcription.parakeet_vocab,
            "tdt-600m.tokenizer.vocab"
        );
        assert_eq!(config.diarization.engine, "auto");
        assert_eq!(config.diarization.model, "legacy");
        assert_eq!(config.summarization.engine, "none");
        assert!(!config.copilot.enabled);
        assert_eq!(config.copilot.surface, "tui");
        assert_eq!(config.copilot.mode, "generic");
        assert_eq!(config.copilot.fast_provider, "auto-local");
        assert_eq!(config.copilot.resolved_fast_provider(), "auto-local");
        assert_eq!(config.copilot.fast_model, DEFAULT_COPILOT_MODEL);
        assert!(!config.copilot.allow_cloud);
        assert_eq!(
            config.copilot.arming_behavior,
            CopilotArmingBehavior::AskEachMeeting
        );
        assert!(config.copilot.meeting_goal.is_none());
        assert!(config.copilot.critical_notifications_only);
        assert!(!config.copilot.onboarding_seen);
        assert_eq!(config.copilot.nudge_ttl_ms, 12_000);
        assert_eq!(config.copilot.target_latency_ms, 5_000);
        assert!(config.copilot.history_grounding);
        assert!(config.copilot.live_partials);
        assert_eq!(config.copilot.partial_debounce_ms, 250);
        assert_eq!(config.copilot.depth_refresh_secs, 60);
        assert_eq!(config.copilot.grounding_refresh_secs, 15);
        assert_eq!(config.search.engine, "builtin");
        assert!(!config.daily_notes.enabled);
        assert_eq!(config.dictation.backend, "auto");
        assert!(config.dictation.accumulate);
        assert!(config.call_detection.enabled);
        assert_eq!(config.watch.settle_delay_ms, 2000);
        assert!(!config.watch.extensions.is_empty());
        assert!(!config.recording.auto_call_intent);
        assert!(!config.recording.allow_degraded_call_capture);
        assert_eq!(config.recording.capture_backend, "cpal");
        assert_eq!(config.consent.mode, ConsentMode::Remind);
        assert!(config.consent.default_basis.is_none());
        assert!(config.consent.disclosure_script.contains("Minutes"));
    }

    #[test]
    fn copilot_model_manifest_selects_every_ram_and_platform_tier() {
        let cases = [
            (128, true, "beast", "qwen3.5:35b-a3b-nvfp4"),
            (64, true, "beast", "qwen3.5:35b-a3b-nvfp4"),
            (63, true, "strong", "gemma4:26b-mlx"),
            (32, true, "strong", "gemma4:26b-mlx"),
            (31, true, "mainstream", "qwen3.5:9b-mlx"),
            (16, true, "mainstream", "qwen3.5:9b-mlx"),
            (15, true, "modest", "qwen3.5:4b-mlx"),
            (4, true, "modest", "qwen3.5:4b-mlx"),
            (128, false, "beast", "qwen3.5:35b-a3b"),
            (48, false, "strong", "gemma4:26b"),
            (24, false, "mainstream", "qwen3.5:9b"),
            (8, false, "modest", "qwen3.5:4b"),
        ];

        for (ram_gb, apple_silicon, expected_tier, expected_model) in cases {
            assert_eq!(
                decide_copilot_model(ram_gb, apple_silicon, None, &[]),
                CopilotModelDecision::ProbeManifest {
                    tier: expected_tier,
                    model_tag: expected_model,
                    approx_download_gb: COPILOT_MODEL_TIERS
                        .iter()
                        .find(|tier| tier.name == expected_tier)
                        .unwrap()
                        .approx_download_gb,
                }
            );
        }
    }

    #[test]
    fn copilot_model_decision_steps_down_after_slow_probes() {
        let slow_beast = CopilotModelProbeResult {
            model_tag: "qwen3.5:35b-a3b-nvfp4".into(),
            within_budget: false,
        };
        assert!(matches!(
            decide_copilot_model(128, true, None, std::slice::from_ref(&slow_beast)),
            CopilotModelDecision::ProbeManifest {
                tier: "strong",
                model_tag: "gemma4:26b-mlx",
                ..
            }
        ));

        let probes = [
            slow_beast,
            CopilotModelProbeResult {
                model_tag: "gemma4:26b-mlx".into(),
                within_budget: false,
            },
            CopilotModelProbeResult {
                model_tag: "qwen3.5:9b-mlx".into(),
                within_budget: true,
            },
        ];
        assert!(matches!(
            decide_copilot_model(128, true, None, &probes),
            CopilotModelDecision::SelectedManifest {
                tier: "mainstream",
                model_tag: "qwen3.5:9b-mlx",
                ..
            }
        ));
    }

    #[test]
    fn copilot_model_decision_never_clobbers_user_override() {
        assert_eq!(
            decide_copilot_model(
                128,
                true,
                Some("custom/private-coach:latest"),
                &[CopilotModelProbeResult {
                    model_tag: "custom/private-coach:latest".into(),
                    within_budget: false,
                }],
            ),
            CopilotModelDecision::UserOverride {
                model_tag: "custom/private-coach:latest".into(),
            }
        );
    }

    #[test]
    fn copilot_model_decision_reports_when_every_tier_is_slow() {
        let probes = COPILOT_MODEL_TIERS
            .iter()
            .map(|tier| CopilotModelProbeResult {
                model_tag: tier.apple_silicon_model.into(),
                within_budget: false,
            })
            .collect::<Vec<_>>();

        assert_eq!(
            decide_copilot_model(128, true, None, &probes),
            CopilotModelDecision::NoManifestModelWithinBudget
        );
    }

    #[test]
    fn copilot_manifest_excludes_disqualified_legacy_model() {
        assert!(!copilot_manifest_contains(LEGACY_COPILOT_MODEL));
        for tier in COPILOT_MODEL_TIERS {
            assert!(copilot_manifest_contains(tier.apple_silicon_model));
            assert!(copilot_manifest_contains(tier.portable_model));
        }
    }

    #[test]
    fn copilot_config_deserializes_independently_from_summarization() {
        let parsed: Config = toml::from_str(
            r#"
            [summarization]
            engine = "none"

            [copilot]
            enabled = true
            surface = "stdout"
            mode = "decision"
            fast_provider = "ollama"
            fast_model = "qwen3:4b"
            allow_cloud = false
            meeting_goal = "Leave with a clear next step"
            arming_behavior = "automatic"
            critical_notifications_only = false
            onboarding_seen = true
            nudge_ttl_ms = 9000
            target_latency_ms = 3500
            history_grounding = false
            live_partials = false
            partial_debounce_ms = 400
            depth_refresh_secs = 75
            grounding_refresh_secs = 20
            "#,
        )
        .unwrap();

        assert_eq!(parsed.summarization.engine, "none");
        assert!(parsed.copilot.enabled);
        assert_eq!(parsed.copilot.surface, "stdout");
        assert_eq!(parsed.copilot.mode, "decision");
        assert_eq!(parsed.copilot.resolved_fast_provider(), "ollama");
        assert_eq!(parsed.copilot.fast_model, "qwen3:4b");
        assert_eq!(
            parsed.copilot.meeting_goal.as_deref(),
            Some("Leave with a clear next step")
        );
        assert_eq!(
            parsed.copilot.arming_behavior,
            CopilotArmingBehavior::Automatic
        );
        assert!(!parsed.copilot.critical_notifications_only);
        assert!(parsed.copilot.onboarding_seen);
        assert_eq!(parsed.copilot.nudge_ttl_ms, 9_000);
        assert_eq!(parsed.copilot.target_latency_ms, 3_500);
        assert!(!parsed.copilot.history_grounding);
        assert!(!parsed.copilot.live_partials);
        assert_eq!(parsed.copilot.partial_debounce_ms, 400);
        assert_eq!(parsed.copilot.depth_refresh_secs, 75);
        assert_eq!(parsed.copilot.grounding_refresh_secs, 20);
    }

    #[test]
    fn consent_config_deserializes_modes_and_defaults() {
        let parsed: Config = toml::from_str(
            r#"
            [consent]
            mode = "require"
            disclosure_script = "Please acknowledge recording."
            default_basis = "notice_in_invite"
            "#,
        )
        .unwrap();

        assert_eq!(parsed.consent.mode, ConsentMode::Require);
        assert_eq!(
            parsed.consent.disclosure_script,
            "Please acknowledge recording."
        );
        assert_eq!(
            parsed.consent.default_basis.as_deref(),
            Some("notice_in_invite")
        );
    }

    #[test]
    fn missing_consent_config_uses_defaults() {
        let parsed: Config = toml::from_str("").unwrap();

        assert_eq!(parsed.consent.mode, ConsentMode::Remind);
        assert!(parsed.consent.default_basis.is_none());
    }

    #[test]
    fn missing_config_file_returns_defaults() {
        let config = Config::load_from(Path::new("/nonexistent/config.toml"));
        assert_eq!(config.transcription.model, "small");
    }

    #[test]
    fn strict_load_rejects_malformed_existing_config_without_leaking_contents() {
        let directory = tempfile::TempDir::new().unwrap();
        let path = directory.path().join("config.toml");
        std::fs::write(&path, "[knowledge\nPRIVATE-CONFIG-CANARY").unwrap();
        let error = Config::load_strict_from(&path).unwrap_err();
        assert!(error.contains("malformed"));
        assert!(!error.contains("PRIVATE-CONFIG-CANARY"));
        assert!(!Config::load_from(&path).knowledge.enabled);
    }

    #[test]
    fn old_whisper_dictation_default_moves_to_auto_once() {
        let directory = tempfile::TempDir::new().unwrap();
        let path = directory.path().join("config.toml");
        std::fs::write(&path, "[dictation]\nbackend = \"whisper\"\n").unwrap();

        let migrated = Config::load_with_migrations_from(&path);
        assert_eq!(migrated.dictation.backend, "auto");
        assert!(migrated.dictation.auto_engine_migrated);
        // Persisted, so the move does not depend on running again.
        let on_disk = Config::load_strict_from(&path).unwrap();
        assert_eq!(on_disk.dictation.backend, "auto");
        assert!(on_disk.dictation.auto_engine_migrated);

        // A deliberate choice of Whisper after the move is left alone.
        let mut chosen = on_disk;
        chosen.dictation.backend = "whisper".into();
        chosen.save_to(&path).unwrap();
        assert_eq!(
            Config::load_with_migrations_from(&path).dictation.backend,
            "whisper"
        );
    }

    #[test]
    fn dictation_migration_keeps_comments_and_appends_when_missing() {
        let directory = tempfile::TempDir::new().unwrap();
        let path = directory.path().join("config.toml");
        std::fs::write(
            &path,
            "# mine\nmystery = \"keep-me\"\n\n[dictation]\n# engine\nbackend = \"whisper\" # old\nmodel = \"small\"\n",
        )
        .unwrap();
        Config::load_with_migrations_from(&path);
        let raw = std::fs::read_to_string(&path).unwrap();
        assert!(
            raw.contains("# mine")
                && raw.contains("mystery = \"keep-me\"")
                && raw.contains("# engine")
        );
        assert!(raw.contains("backend = \"auto\"") && raw.contains("auto_engine_migrated = true"));
        assert!(raw.contains("model = \"small\""));

        std::fs::write(&path, "[transcription]\nmodel = \"small\"\n").unwrap();
        let config = Config::load_with_migrations_from(&path);
        assert_eq!(config.dictation.backend, "auto");
        let raw = std::fs::read_to_string(&path).unwrap();
        assert!(raw.contains("[transcription]\nmodel = \"small\""));
        assert!(raw.contains("[dictation]\nauto_engine_migrated = true"));
    }

    #[test]
    fn dictation_migration_keeps_non_default_engines() {
        let directory = tempfile::TempDir::new().unwrap();
        let path = directory.path().join("config.toml");
        std::fs::write(&path, "[dictation]\nbackend = \"sherpa\"\n").unwrap();
        let migrated = Config::load_with_migrations_from(&path);
        assert_eq!(migrated.dictation.backend, "sherpa");
        assert!(migrated.dictation.auto_engine_migrated);
        assert_eq!(Config::default().dictation.backend, "auto");
    }

    #[test]
    fn malformed_config_migrations_preserve_original_bytes_and_report_location() {
        let directory = tempfile::TempDir::new().unwrap();
        let path = directory.path().join("config.toml");
        let contents = "[transcription]\nmodel = \"PRIVATE-CONFIG-CANARY\n";
        std::fs::write(&path, contents).unwrap();
        let error = Config::load_strict_from(&path).unwrap_err();
        assert!(error.contains("line 2"));
        assert!(!error.contains("PRIVATE-CONFIG-CANARY"));
        assert_eq!(
            Config::load_with_migrations_from(&path).transcription.model,
            "small"
        );
        assert_eq!(std::fs::read_to_string(&path).unwrap(), contents);
        assert!(Config::default().save_to(&path).is_err());
        assert_eq!(std::fs::read_to_string(&path).unwrap(), contents);
        std::fs::write(&path, "[transcription]\nmodel = \"base\"\n").unwrap();
        assert_eq!(
            Config::load_strict_from(&path).unwrap().transcription.model,
            "base"
        );
    }

    #[cfg(unix)]
    #[test]
    fn broken_config_symlink_is_an_error_instead_of_a_first_run() {
        let directory = tempfile::TempDir::new().unwrap();
        let path = directory.path().join("config.toml");
        std::os::unix::fs::symlink(directory.path().join("missing.toml"), &path).unwrap();
        assert!(Config::load_strict_from(&path)
            .unwrap_err()
            .contains("could not be read"));
        Config::load_with_migrations_from(&path);
        assert!(std::fs::symlink_metadata(&path)
            .unwrap()
            .file_type()
            .is_symlink());
        assert!(!directory.path().join("missing.toml").exists());
    }

    #[test]
    fn string_setting_upsert_creates_a_fresh_minimal_config() {
        let directory = tempfile::TempDir::new().unwrap();
        let path = directory.path().join("nested/minutes/config.toml");

        Config::upsert_string_setting_at(&path, "transcription", "model", "base").unwrap();

        let raw = std::fs::read_to_string(&path).unwrap();
        assert!(raw.contains("[transcription]"));
        assert!(raw.contains("model = \"base\""));
        assert_eq!(
            Config::load_strict_from(&path).unwrap().transcription.model,
            "base"
        );
    }

    #[test]
    fn full_save_preserves_future_tables_nested_fields_and_comments() {
        let directory = TempDir::new().unwrap();
        let path = directory.path().join("config.toml");
        std::fs::write(
            &path,
            r#"# A newer build wrote this.
future_root = "keep"
[transcription]
model = "tiny" # Keep the explanation.
future_decoder = { mode = "fast", version = 3 }
[future_voice]
voice = "Kore"
[future_voice.reasoning]
enabled = true
"#,
        )
        .unwrap();
        let mut config = Config::load_strict_from(&path).unwrap();
        config.transcription.model = "base".into();
        config.save_to(&path).unwrap();
        let raw = std::fs::read_to_string(&path).unwrap();
        let parsed: toml::Value = toml::from_str(&raw).unwrap();
        assert!(raw.contains("# A newer build wrote this."));
        assert!(raw.contains("# Keep the explanation."));
        assert_eq!(parsed["future_root"].as_str(), Some("keep"));
        assert_eq!(parsed["future_voice"]["voice"].as_str(), Some("Kore"));
        assert_eq!(
            parsed["future_voice"]["reasoning"]["enabled"].as_bool(),
            Some(true)
        );
        assert_eq!(
            parsed["transcription"]["future_decoder"]["version"].as_integer(),
            Some(3)
        );
        assert_eq!(parsed["transcription"]["model"].as_str(), Some("base"));
        config.save_to(&path).unwrap();
        assert_eq!(std::fs::read_to_string(&path).unwrap(), raw);
    }

    #[test]
    fn full_save_clears_known_options_without_removing_unknown_inline_fields() {
        let directory = TempDir::new().unwrap();
        let path = directory.path().join("config.toml");
        std::fs::write(
            &path,
            "transcription = { model = 'tiny', language = 'es', future = 42 }\n",
        )
        .unwrap();
        let mut config = Config::load_strict_from(&path).unwrap();
        config.transcription.language = None;
        config.transcription.model = "base".into();
        config.save_to(&path).unwrap();
        let parsed: toml::Value = toml::from_str(&std::fs::read_to_string(&path).unwrap()).unwrap();
        assert!(parsed["transcription"].get("language").is_none());
        assert_eq!(parsed["transcription"]["future"].as_integer(), Some(42));
        assert_eq!(
            Config::load_strict_from(&path).unwrap().transcription.model,
            "base"
        );
    }

    #[test]
    fn full_save_refuses_malformed_or_wrong_typed_existing_config() {
        let directory = TempDir::new().unwrap();
        let path = directory.path().join("config.toml");
        for original in [
            "[broken\nPRIVATE-CANARY",
            "[voice_live]\nenabled = 'PRIVATE-CANARY'\n",
        ] {
            std::fs::write(&path, original).unwrap();
            let error = Config::default().save_to(&path).unwrap_err();
            assert_eq!(error.kind(), std::io::ErrorKind::InvalidData);
            assert!(!error.to_string().contains("PRIVATE-CANARY"));
            assert_eq!(std::fs::read_to_string(&path).unwrap(), original);
        }
    }

    #[test]
    fn dogfood_data_root_requires_an_absolute_path_and_preserves_the_default() {
        let directory = TempDir::new().unwrap();
        let home = directory.path().join("home");
        let isolated = directory.path().join("isolated");
        assert_eq!(minutes_dir_from(None, home.clone()), home.join(".minutes"));
        for invalid in [OsString::new(), OsString::from("relative/state")] {
            assert_eq!(
                minutes_dir_from(Some(invalid), home.clone()),
                home.join(".minutes")
            );
        }
        assert_eq!(
            minutes_dir_from(Some(isolated.clone().into_os_string()), home),
            isolated
        );
    }

    #[test]
    fn config_override_does_not_change_the_shared_default() {
        let shared = PathBuf::from("shared/minutes/config.toml");
        let voice = PathBuf::from("private/voice.toml");
        assert_eq!(
            config_path_override(Some(voice.clone().into_os_string()), shared.clone()),
            voice
        );
        assert_eq!(
            config_path_override(Some(OsString::new()), shared.clone()),
            shared
        );
        assert_eq!(config_path_override(None, shared.clone()), shared);
    }

    #[cfg(unix)]
    #[test]
    fn full_save_is_private_and_refuses_symlinks() {
        use std::os::unix::fs::{symlink, PermissionsExt};
        let directory = TempDir::new().unwrap();
        let path = directory.path().join("nested/config.toml");
        Config::default().save_to(&path).unwrap();
        assert_eq!(
            std::fs::metadata(&path).unwrap().permissions().mode() & 0o777,
            0o600
        );
        let link = directory.path().join("linked.toml");
        symlink(&path, &link).unwrap();
        let before = std::fs::read(&path).unwrap();
        assert!(Config::default().save_to(&link).is_err());
        assert_eq!(std::fs::read(&path).unwrap(), before);
    }

    #[test]
    fn string_setting_upsert_preserves_comments_and_unknown_sections() {
        let directory = tempfile::TempDir::new().unwrap();
        let path = directory.path().join("config.toml");
        std::fs::write(
            &path,
            r#"# Keep this founder note.
[transcription]
model = "tiny" # Keep this model note.
language = "es"

[future_product]
launch_mode = "careful"
"#,
        )
        .unwrap();

        Config::upsert_string_setting_at(&path, "transcription", "model", "small").unwrap();

        let raw = std::fs::read_to_string(&path).unwrap();
        assert!(raw.contains("# Keep this founder note."));
        assert!(raw.contains("# Keep this model note."));
        assert!(raw.contains("language = \"es\""));
        assert!(raw.contains("[future_product]"));
        assert!(raw.contains("launch_mode = \"careful\""));
        assert_eq!(
            Config::load_strict_from(&path).unwrap().transcription.model,
            "small"
        );
    }

    #[test]
    fn string_setting_upsert_leaves_a_malformed_config_untouched() {
        let directory = tempfile::TempDir::new().unwrap();
        let path = directory.path().join("config.toml");
        let original = b"[transcription\nPRIVATE-CONFIG-CANARY";
        std::fs::write(&path, original).unwrap();

        let error =
            Config::upsert_string_setting_at(&path, "transcription", "model", "small").unwrap_err();

        assert_eq!(error.kind(), std::io::ErrorKind::InvalidData);
        assert!(!error.to_string().contains("PRIVATE-CONFIG-CANARY"));
        assert_eq!(std::fs::read(&path).unwrap(), original);
    }

    #[test]
    fn config_path_falls_back_to_home_dot_config_when_xdg_unset() {
        let home = PathBuf::from("/tmp/test-home");
        let path = config_path_from(None, home.clone());

        assert_eq!(path, home.join(".config/minutes/config.toml"));
    }

    #[test]
    fn config_path_uses_xdg_config_home_when_set() {
        let path = config_path_from(
            Some(OsString::from("/tmp/test-config")),
            PathBuf::from("/tmp/test-home"),
        );

        assert_eq!(path, PathBuf::from("/tmp/test-config/minutes/config.toml"));
    }

    #[test]
    fn config_path_falls_back_when_xdg_config_home_is_empty() {
        let home = PathBuf::from("/tmp/test-home");
        let path = config_path_from(Some(OsString::new()), home.clone());

        assert_eq!(path, home.join(".config/minutes/config.toml"));
    }

    #[test]
    fn partial_config_merges_with_defaults() {
        let dir = TempDir::new().unwrap();
        let config_path = dir.path().join("config.toml");
        std::fs::write(
            &config_path,
            r#"
[transcription]
model = "large-v3"
"#,
        )
        .unwrap();

        let config = Config::load_from(&config_path);
        assert_eq!(config.transcription.model, "large-v3");
        // Other fields should be defaults
        assert_eq!(config.transcription.min_words, 3);
        assert_eq!(config.diarization.engine, "auto");
        assert!(!config.daily_notes.enabled);
        assert!(config.dictation.accumulate);
    }

    #[test]
    fn default_language_is_none() {
        let config = Config::default();
        assert_eq!(config.transcription.language, None);
    }

    #[test]
    fn language_can_be_set_from_toml() {
        let dir = TempDir::new().unwrap();
        let config_path = dir.path().join("config.toml");
        std::fs::write(
            &config_path,
            r#"
[transcription]
language = "es"
"#,
        )
        .unwrap();

        let config = Config::load_from(&config_path);
        assert_eq!(config.transcription.language, Some("es".into()));
    }

    #[test]
    fn omitted_language_defaults_to_none() {
        let dir = TempDir::new().unwrap();
        let config_path = dir.path().join("config.toml");
        std::fs::write(
            &config_path,
            r#"
[transcription]
model = "tiny"
"#,
        )
        .unwrap();

        let config = Config::load_from(&config_path);
        assert_eq!(config.transcription.language, None);
    }

    #[test]
    fn invalid_toml_returns_defaults() {
        let dir = TempDir::new().unwrap();
        let config_path = dir.path().join("config.toml");
        std::fs::write(&config_path, "this is not valid toml {{{").unwrap();

        let config = Config::load_from(&config_path);
        assert_eq!(config.transcription.model, "small");
        assert!(config.dictation.accumulate);
    }

    #[test]
    fn parakeet_config_from_toml() {
        let dir = TempDir::new().unwrap();
        let config_path = dir.path().join("config.toml");
        std::fs::write(
            &config_path,
            r#"
[transcription]
engine = "parakeet"
parakeet_model = "tdt-600m"
parakeet_binary = "/usr/local/bin/parakeet"
"#,
        )
        .unwrap();

        let config = Config::load_from(&config_path);
        assert_eq!(config.transcription.engine, "parakeet");
        assert_eq!(config.transcription.parakeet_model, "tdt-600m");
        assert_eq!(
            config.transcription.parakeet_binary,
            "/usr/local/bin/parakeet"
        );
        assert!(config.transcription.parakeet_sidecar_enabled.is_none());
        // Other fields should be defaults
        assert_eq!(config.transcription.model, "small");
        assert_eq!(config.transcription.min_words, 3);
    }

    #[test]
    fn omitted_engine_defaults_to_auto() {
        let dir = TempDir::new().unwrap();
        let config_path = dir.path().join("config.toml");
        std::fs::write(
            &config_path,
            r#"
[transcription]
model = "tiny"
"#,
        )
        .unwrap();

        let config = Config::load_from(&config_path);
        assert_eq!(config.transcription.engine, "auto");
        assert_eq!(config.transcription.parakeet_binary, "parakeet");
    }

    #[test]
    fn effective_live_transcript_backend_inherits_batch_engine_by_default() {
        let mut config = Config::default();
        config.transcription.engine = "parakeet".into();

        assert_eq!(config.standalone_live_backend_setting(), "inherit");
        assert_eq!(config.effective_live_transcript_backend(), "parakeet");
    }

    #[test]
    fn effective_live_transcript_backend_keeps_auto_on_whisper() {
        let config = Config::default();
        assert_eq!(config.transcription.engine, "auto");
        assert_eq!(config.effective_live_transcript_backend(), "whisper");
    }

    #[test]
    fn effective_live_transcript_backend_preserves_legacy_apple_engine_configs() {
        let mut config = Config::default();
        config.transcription.engine = "apple-speech".into();

        assert_eq!(config.standalone_live_backend_setting(), "inherit");
        assert_eq!(config.effective_live_transcript_backend(), "apple-speech");
    }

    #[test]
    fn live_transcript_backend_can_be_set_from_toml() {
        let dir = TempDir::new().unwrap();
        let config_path = dir.path().join("config.toml");
        std::fs::write(
            &config_path,
            r#"
[transcription]
engine = "whisper"

[live_transcript]
backend = "apple-speech"
"#,
        )
        .unwrap();

        let config = Config::load_from(&config_path);
        assert_eq!(config.live_transcript.backend, "apple-speech");
        assert_eq!(config.effective_live_transcript_backend(), "apple-speech");
        assert_eq!(config.transcription.engine, "whisper");
    }

    #[test]
    fn recording_sidecar_defaults_on_and_can_be_turned_off_from_toml() {
        assert!(LiveTranscriptConfig::default().recording_sidecar);

        let dir = TempDir::new().unwrap();
        let config_path = dir.path().join("config.toml");
        std::fs::write(
            &config_path,
            r#"
[live_transcript]
recording_sidecar = false
"#,
        )
        .unwrap();

        let config = Config::load_from(&config_path);
        assert!(!config.live_transcript.recording_sidecar);
    }

    #[test]
    fn parakeet_sidecar_flag_can_be_enabled_from_toml() {
        let dir = TempDir::new().unwrap();
        let config_path = dir.path().join("config.toml");
        std::fs::write(
            &config_path,
            r#"
[transcription]
parakeet_sidecar_enabled = true
"#,
        )
        .unwrap();

        let config = Config::load_from(&config_path);
        assert_eq!(config.transcription.parakeet_sidecar_enabled, Some(true));
    }

    #[test]
    fn parakeet_fp16_blacklist_reset_flag_can_be_enabled_from_toml() {
        let dir = TempDir::new().unwrap();
        let config_path = dir.path().join("config.toml");
        std::fs::write(
            &config_path,
            r#"
[transcription]
parakeet_fp16_blacklist_reset = true
"#,
        )
        .unwrap();

        let config = Config::load_from(&config_path);
        assert!(config.transcription.parakeet_fp16_blacklist_reset);
    }

    #[test]
    fn dictation_accumulate_can_be_disabled_from_toml() {
        let dir = TempDir::new().unwrap();
        let config_path = dir.path().join("config.toml");
        std::fs::write(
            &config_path,
            r#"
[dictation]
accumulate = false
"#,
        )
        .unwrap();

        let config = Config::load_from(&config_path);
        assert!(!config.dictation.accumulate);
    }

    #[test]
    fn dictation_voice_commands_and_explicit_snippets_load_from_toml() {
        let dir = TempDir::new().unwrap();
        let config_path = dir.path().join("config.toml");
        std::fs::write(
            &config_path,
            r#"
[dictation]
voice_commands_enabled = false
voice_snippets = { "sign off" = "Best,\nMat" }
history_policy = "off"
"#,
        )
        .unwrap();

        let config = Config::load_from(&config_path);
        assert!(!config.dictation.voice_commands_enabled);
        assert_eq!(config.dictation.history_policy, "off");
        assert_eq!(
            config
                .dictation
                .voice_snippets
                .get("sign off")
                .map(String::as_str),
            Some("Best,\nMat")
        );
    }

    #[test]
    fn dictation_backend_can_be_selected_from_toml() {
        let dir = TempDir::new().unwrap();
        let config_path = dir.path().join("config.toml");
        std::fs::write(
            &config_path,
            r#"
[dictation]
backend = "apple-speech"
"#,
        )
        .unwrap();

        let config = Config::load_from(&config_path);
        assert_eq!(config.dictation.backend, "apple-speech");
        assert_eq!(config.transcription.engine, "auto");
    }

    #[test]
    fn dictation_backend_accepts_parakeet_without_changing_batch_engine() {
        let dir = TempDir::new().unwrap();
        let config_path = dir.path().join("config.toml");
        std::fs::write(
            &config_path,
            r#"
[dictation]
backend = "parakeet"
"#,
        )
        .unwrap();

        let config = Config::load_from(&config_path);
        assert_eq!(config.dictation.backend, "parakeet");
        assert_eq!(config.transcription.engine, "auto");
    }

    // ── Call detection: stop-when-call-ends opt-in ────────────

    #[test]
    fn auto_record_requires_opt_in_and_a_supported_selected_app() {
        let mut config = CallDetectionConfig::default();
        assert!(!config.auto_record_enabled_for("MSTeams"));
        config.auto_record = true;
        assert!(config.auto_record_enabled_for("Microsoft Teams"));
        assert!(config.auto_record_enabled_for("zoom.us"));
        for app in ["teams-web", "google-meet", "WhatsApp", "MSTeams impostor"] {
            config.auto_record_apps.push(app.into());
            assert!(!config.auto_record_enabled_for(app));
        }
        config.auto_record_apps.clear();
        assert!(!config.auto_record_enabled_for("MSTeams"));
        config.auto_record_apps.push("MSTeams".into());
        config.enabled = false;
        assert!(!config.auto_record_enabled_for("MSTeams"));
    }

    #[test]
    fn auto_record_old_config_stays_off_and_explicit_empty_list_round_trips() {
        let old: CallDetectionConfig = toml::from_str("enabled = true").unwrap();
        assert!(!old.auto_record);
        assert!(old.show_window_on_auto_record);
        let selected: CallDetectionConfig = toml::from_str(
            "auto_record = true\nshow_window_on_auto_record = false\nauto_record_apps = []",
        )
        .unwrap();
        assert!(selected.auto_record);
        assert!(!selected.show_window_on_auto_record);
        assert!(selected.auto_record_apps.is_empty());
        let again: CallDetectionConfig =
            toml::from_str(&toml::to_string(&selected).unwrap()).unwrap();
        assert!(again.auto_record);
        assert!(!again.show_window_on_auto_record);
        assert!(again.auto_record_apps.is_empty());
    }

    #[test]
    fn stop_when_call_ends_is_off_by_default() {
        let config = Config::default();
        assert!(!config.call_detection.stop_when_call_ends);
        assert_eq!(config.call_detection.call_end_stop_countdown_secs, 30);
    }

    #[test]
    fn stop_when_call_ends_round_trips_through_toml() {
        let dir = TempDir::new().unwrap();
        let config_path = dir.path().join("config.toml");
        std::fs::write(
            &config_path,
            r#"
[call_detection]
enabled = true
stop_when_call_ends = true
call_end_stop_countdown_secs = 45
"#,
        )
        .unwrap();

        let config = Config::load_from(&config_path);
        assert!(config.call_detection.stop_when_call_ends);
        assert_eq!(config.call_detection.call_end_stop_countdown_secs, 45);
        // Sibling fields still populated from defaults.
        assert_eq!(config.call_detection.poll_interval_secs, 1);
        assert!(!config.call_detection.apps.is_empty());
    }

    #[test]
    fn stop_when_call_ends_omitted_keeps_default_off() {
        let dir = TempDir::new().unwrap();
        let config_path = dir.path().join("config.toml");
        std::fs::write(
            &config_path,
            r#"
[call_detection]
enabled = true
"#,
        )
        .unwrap();

        let config = Config::load_from(&config_path);
        assert!(!config.call_detection.stop_when_call_ends);
        assert_eq!(config.call_detection.call_end_stop_countdown_secs, 30);
    }

    // ── Palette config + upgrade migration ────────────────────

    #[test]
    fn palette_default_is_enabled() {
        let config = Config::default();
        assert!(config.palette.shortcut_enabled);
        assert_eq!(config.palette.shortcut, "CmdOrCtrl+Shift+K");
    }

    #[test]
    fn global_hotkey_and_notifications_defaults_match_legacy_startup() {
        let config = Config::default();
        // Quick-Thought hotkey: disabled, CmdOrCtrl+Shift+M (HOTKEY_CHOICES[0]).
        assert!(!config.global_hotkey.shortcut_enabled);
        assert_eq!(config.global_hotkey.shortcut, "CmdOrCtrl+Shift+M");
        // Completion notifications default-on, preserving prior behavior.
        assert!(config.notifications.completion_enabled);
        // Coach alerts are opt-in and hidden-HUD-only.
        assert!(!config.notifications.copilot_critical_enabled);
    }

    #[test]
    fn workspace_program_status_defaults_on_and_parses_off() {
        let default: Config = toml::from_str("[transcription]\n").unwrap();
        assert_eq!(default.workspace.program_status, "auto");
        assert!(default.workspace.program_status_enabled());

        let off: Config = toml::from_str("[workspace]\nprogram_status = \"off\"\n").unwrap();
        assert!(!off.workspace.program_status_enabled());

        for value in ["OFF", " never ", "false"] {
            let config = WorkspaceConfig {
                program_status: value.into(),
            };
            assert!(!config.program_status_enabled(), "{value:?}");
        }
        let unknown = WorkspaceConfig {
            program_status: "sometimes".into(),
        };
        assert!(unknown.program_status_enabled());
    }

    #[test]
    fn old_config_without_new_sections_still_loads() {
        // An old config.toml that predates [global_hotkey] / [notifications]
        // must still deserialize (backward compatibility), falling back to the
        // section defaults via `#[serde(default)]`.
        let parsed: Config = toml::from_str(
            "[transcription]\nengine = \"whisper\"\n\n[palette]\nshortcut_enabled = false\nshortcut = \"CmdOrCtrl+Shift+K\"\n",
        )
        .expect("old config without new sections must load");
        assert!(!parsed.global_hotkey.shortcut_enabled);
        assert_eq!(parsed.global_hotkey.shortcut, "CmdOrCtrl+Shift+M");
        assert!(parsed.notifications.completion_enabled);
        assert!(!parsed.notifications.copilot_critical_enabled);
    }

    #[test]
    fn new_sections_round_trip_through_toml() {
        let mut config = Config::default();
        config.global_hotkey.shortcut_enabled = true;
        config.global_hotkey.shortcut = "CmdOrCtrl+Shift+J".into();
        config.notifications.completion_enabled = false;
        config.notifications.copilot_critical_enabled = true;

        let out = toml::to_string(&config).unwrap();
        let parsed: Config = toml::from_str(&out).unwrap();
        assert!(parsed.global_hotkey.shortcut_enabled);
        assert_eq!(parsed.global_hotkey.shortcut, "CmdOrCtrl+Shift+J");
        assert!(!parsed.notifications.completion_enabled);
        assert!(parsed.notifications.copilot_critical_enabled);
    }

    #[test]
    fn raw_toml_has_section_matches_top_level_headers() {
        assert!(raw_toml_has_section("[palette]\nx = 1\n", "palette"));
        assert!(raw_toml_has_section("# header\n[palette]", "palette"));
        assert!(raw_toml_has_section(
            "[other]\nx=1\n\n[palette]\ny=2\n",
            "palette"
        ));
    }

    #[test]
    fn raw_toml_has_section_ignores_commented_headers() {
        assert!(!raw_toml_has_section("# [palette]\n", "palette"));
        assert!(!raw_toml_has_section("  # [palette]\n", "palette"));
    }

    #[test]
    fn raw_toml_has_section_rejects_non_matching_sections() {
        assert!(!raw_toml_has_section("[dictation]\n", "palette"));
        assert!(!raw_toml_has_section("[palette.inner]\n", "palette"));
    }

    #[test]
    fn raw_toml_has_setting_in_section_matches_exact_key() {
        let raw = r#"
[live_transcript]
backend = "apple-speech"
shortcut = "CmdOrCtrl+Shift+L"
"#;

        assert!(raw_toml_has_setting_in_section(
            raw,
            "live_transcript",
            "backend"
        ));
        assert!(!raw_toml_has_setting_in_section(
            raw,
            "live_transcript",
            "missing"
        ));
    }

    #[test]
    fn append_palette_section_preserves_existing_text() {
        let raw = "# keep this comment\nunknown_key = 7\n";
        let appended = append_palette_section(raw, &PaletteConfig::default());

        assert!(appended.starts_with("# keep this comment\nunknown_key = 7\n"));
        assert!(raw_toml_has_section(&appended, "palette"));
        assert!(appended.contains("shortcut_enabled = true"));
        assert!(appended.contains("shortcut = \"CmdOrCtrl+Shift+K\""));
    }

    #[test]
    fn fresh_install_keeps_palette_enabled() {
        let dir = TempDir::new().unwrap();
        let config_path = dir.path().join("config.toml");
        // No file exists — fresh install path.
        let config = Config::load_with_migrations_from(&config_path);
        assert!(
            config.palette.shortcut_enabled,
            "fresh install should default palette shortcut to ENABLED"
        );
        // And the migration should NOT have created a file out of thin air.
        // Fresh installs leave config creation to a later save() call.
        assert!(
            !config_path.exists(),
            "migration should not materialize a config file on fresh install"
        );
    }

    #[test]
    fn upgrade_persists_palette_section_at_default_enabled() {
        // Existing config without a [palette] section: the migration
        // writes the section out at the compiled default, which is
        // ENABLED. Discoverability beats silent opt-out. The desktop
        // app's first-run notification (registered separately on the
        // first launch that sees the migration ran) gives users an
        // explicit consent surface.
        let dir = TempDir::new().unwrap();
        let config_path = dir.path().join("config.toml");
        std::fs::write(
            &config_path,
            r#"
[transcription]
model = "small"
"#,
        )
        .unwrap();

        let config = Config::load_with_migrations_from(&config_path);
        assert!(
            config.palette.shortcut_enabled,
            "upgrade path should keep palette shortcut ENABLED at the default"
        );

        // The migration should have persisted the section to disk so
        // the user can find it next time they open the file AND so
        // the next load is a stable fixpoint.
        let reloaded = std::fs::read_to_string(&config_path).unwrap();
        assert!(
            raw_toml_has_section(&reloaded, "palette"),
            "migration should persist a [palette] section to disk"
        );
        assert!(
            reloaded.contains("[transcription]\nmodel = \"small\""),
            "migration should preserve existing config text, got:\n{}",
            reloaded
        );
        assert!(
            reloaded.contains("shortcut_enabled = true"),
            "persisted migration must encode shortcut_enabled = true, got:\n{}",
            reloaded
        );

        // Second load must be a stable fixpoint.
        let second = Config::load_with_migrations_from(&config_path);
        assert!(second.palette.shortcut_enabled);
    }

    #[test]
    fn upgrade_respects_explicit_palette_section() {
        let dir = TempDir::new().unwrap();
        let config_path = dir.path().join("config.toml");
        std::fs::write(
            &config_path,
            r#"
[transcription]
model = "small"

[palette]
shortcut_enabled = true
shortcut = "CmdOrCtrl+Shift+K"
"#,
        )
        .unwrap();

        let config = Config::load_with_migrations_from(&config_path);
        assert!(
            config.palette.shortcut_enabled,
            "explicit [palette] section must not be overridden by migration"
        );

        // And the on-disk file should be unchanged (no write storm).
        let reloaded = std::fs::read_to_string(&config_path).unwrap();
        assert!(reloaded.contains("shortcut_enabled = true"));
    }

    #[test]
    fn upgrade_respects_user_disabled_palette_section() {
        let dir = TempDir::new().unwrap();
        let config_path = dir.path().join("config.toml");
        std::fs::write(
            &config_path,
            r#"
[palette]
shortcut_enabled = false
"#,
        )
        .unwrap();

        let config = Config::load_with_migrations_from(&config_path);
        assert!(!config.palette.shortcut_enabled);
    }

    #[test]
    fn upgrade_preserves_comments_and_unknown_keys_when_adding_palette() {
        let dir = TempDir::new().unwrap();
        let config_path = dir.path().join("config.toml");
        std::fs::write(
            &config_path,
            "# top comment\nmystery = \"keep-me\"\n\n[transcription]\nmodel = \"small\"\n",
        )
        .unwrap();

        let _ = Config::load_with_migrations_from(&config_path);
        let reloaded = std::fs::read_to_string(&config_path).unwrap();

        assert!(reloaded.contains("# top comment"));
        assert!(reloaded.contains("mystery = \"keep-me\""));
        assert!(raw_toml_has_section(&reloaded, "palette"));
    }

    #[test]
    fn upgrade_migrates_legacy_apple_engine_into_live_backend() {
        let dir = TempDir::new().unwrap();
        let config_path = dir.path().join("config.toml");
        std::fs::write(
            &config_path,
            r#"
[transcription]
engine = "apple-speech"
model = "small"
"#,
        )
        .unwrap();

        let config = Config::load_with_migrations_from(&config_path);
        assert_eq!(config.transcription.engine, "whisper");
        assert_eq!(config.live_transcript.backend, "apple-speech");
        assert_eq!(config.effective_live_transcript_backend(), "apple-speech");

        let reloaded = std::fs::read_to_string(&config_path).unwrap();
        assert!(reloaded.contains("engine = \"whisper\""));
        assert!(reloaded.contains("[live_transcript]"));
        assert!(reloaded.contains("backend = \"apple-speech\""));
    }

    #[test]
    fn upgrade_does_not_override_explicit_live_backend_setting() {
        let dir = TempDir::new().unwrap();
        let config_path = dir.path().join("config.toml");
        std::fs::write(
            &config_path,
            r#"
[transcription]
engine = "apple-speech"

[live_transcript]
backend = "whisper"
"#,
        )
        .unwrap();

        let config = Config::load_with_migrations_from(&config_path);
        assert_eq!(config.transcription.engine, "apple-speech");
        assert_eq!(config.live_transcript.backend, "whisper");
        assert_eq!(config.effective_live_transcript_backend(), "whisper");
    }

    #[test]
    fn upgrade_preserves_legacy_auto_summarization_when_engine_is_missing() {
        let dir = TempDir::new().unwrap();
        let config_path = dir.path().join("config.toml");
        std::fs::write(
            &config_path,
            r#"
[transcription]
model = "small"

[palette]
shortcut_enabled = true
"#,
        )
        .unwrap();

        let config = Config::load_with_migrations_from(&config_path);
        assert_eq!(config.summarization.engine, "auto");

        let reloaded = std::fs::read_to_string(&config_path).unwrap();
        assert!(reloaded.contains("[transcription]\nmodel = \"small\""));
        assert!(reloaded.contains("[palette]\nshortcut_enabled = true"));
        assert!(!reloaded.contains("[summarization]"));
    }

    #[test]
    fn load_from_preserves_legacy_auto_summarization_when_engine_is_missing() {
        let dir = TempDir::new().unwrap();
        let config_path = dir.path().join("config.toml");
        std::fs::write(
            &config_path,
            r#"
[transcription]
model = "small"
"#,
        )
        .unwrap();

        let config = Config::load_from(&config_path);
        assert_eq!(config.summarization.engine, "auto");
    }

    #[test]
    fn upgrade_clears_desktop_only_openai_compatible_env_marker() {
        let dir = TempDir::new().unwrap();
        let config_path = dir.path().join("config.toml");
        std::fs::write(
            &config_path,
            format!(
                r#"
[summarization]
engine = "openai-compatible"
openai_compatible_base_url = "https://openrouter.ai/api/v1"
openai_compatible_model = "openai/gpt-4o-mini"
openai_compatible_api_key_env = "{}"
"#,
                OPENAI_COMPATIBLE_DESKTOP_API_KEY_ENV
            ),
        )
        .unwrap();

        let config = Config::load_with_migrations_from(&config_path);
        assert!(config
            .summarization
            .openai_compatible_api_key_env
            .is_empty());

        let reloaded = std::fs::read_to_string(&config_path).unwrap();
        assert!(reloaded.contains("openai_compatible_api_key_env = \"\""));
    }

    #[test]
    fn load_from_clears_desktop_only_openai_compatible_env_marker() {
        let dir = TempDir::new().unwrap();
        let config_path = dir.path().join("config.toml");
        std::fs::write(
            &config_path,
            format!(
                r#"
[summarization]
engine = "openai-compatible"
openai_compatible_api_key_env = "{}"
"#,
                OPENAI_COMPATIBLE_DESKTOP_API_KEY_ENV
            ),
        )
        .unwrap();

        let config = Config::load_from(&config_path);
        assert!(config
            .summarization
            .openai_compatible_api_key_env
            .is_empty());
    }

    #[test]
    fn openai_compatible_base_url_detects_local_hosts() {
        assert!(openai_compatible_base_url_is_local(
            "http://localhost:11434/v1"
        ));
        assert!(openai_compatible_base_url_is_local(
            "http://127.0.0.1:11434/v1"
        ));
        assert!(openai_compatible_base_url_is_local("http://[::1]:11434/v1"));
        assert!(!openai_compatible_base_url_is_local(
            "https://openrouter.ai/api/v1"
        ));
    }

    #[test]
    fn summarization_language_defaults_to_auto() {
        let config = Config::default();
        assert_eq!(config.summarization.language, "auto");
    }

    #[test]
    fn summarization_language_can_be_set_from_toml() {
        let dir = TempDir::new().unwrap();
        let config_path = dir.path().join("config.toml");
        std::fs::write(
            &config_path,
            r#"
[summarization]
language = "fr"
"#,
        )
        .unwrap();

        let config = Config::load_from(&config_path);
        assert_eq!(config.summarization.language, "fr");
    }

    #[test]
    fn summarization_ollama_threads_can_be_set_from_toml() {
        let dir = TempDir::new().unwrap();
        let config_path = dir.path().join("config.toml");
        std::fs::write(
            &config_path,
            r#"
[summarization]
ollama_threads = 3
"#,
        )
        .unwrap();

        let config = Config::load_from(&config_path);
        assert_eq!(config.summarization.ollama_threads, Some(3));
    }
}

#[cfg(test)]
mod sidecar_tristate_tests {
    use super::*;

    fn parse(snippet: &str) -> Config {
        toml::from_str(&format!("[transcription]\n{snippet}\n")).unwrap()
    }

    #[test]
    fn absent_key_is_auto() {
        assert_eq!(
            parse("engine = \"parakeet\"")
                .transcription
                .parakeet_sidecar_enabled,
            None
        );
    }

    #[test]
    fn legacy_bool_false_is_treated_as_auto() {
        // Pre-0.18.8 full-struct saves wrote `= false` into every config (#295).
        assert_eq!(
            parse("parakeet_sidecar_enabled = false")
                .transcription
                .parakeet_sidecar_enabled,
            None
        );
    }

    #[test]
    fn bool_true_forces_on() {
        assert_eq!(
            parse("parakeet_sidecar_enabled = true")
                .transcription
                .parakeet_sidecar_enabled,
            Some(true)
        );
    }

    #[test]
    fn string_off_forces_off_and_roundtrips() {
        let config = parse("parakeet_sidecar_enabled = \"off\"");
        assert_eq!(config.transcription.parakeet_sidecar_enabled, Some(false));
        let out = toml::to_string_pretty(&config).unwrap();
        assert!(out.contains("parakeet_sidecar_enabled = \"off\""));
        // And the roundtrip survives a re-parse (deliberate off is durable).
        let again: Config = toml::from_str(&out).unwrap();
        assert_eq!(again.transcription.parakeet_sidecar_enabled, Some(false));
    }

    #[test]
    fn auto_serializes_to_no_key() {
        let config = Config::default();
        let out = toml::to_string_pretty(&config).unwrap();
        assert!(!out.contains("parakeet_sidecar_enabled"));
    }

    #[test]
    fn string_auto_and_on_parse() {
        assert_eq!(
            parse("parakeet_sidecar_enabled = \"auto\"")
                .transcription
                .parakeet_sidecar_enabled,
            None
        );
        assert_eq!(
            parse("parakeet_sidecar_enabled = \"on\"")
                .transcription
                .parakeet_sidecar_enabled,
            Some(true)
        );
    }
}

#[cfg(test)]
mod dictation_destination_tests {
    use super::*;

    #[test]
    fn dictation_destination_defaults_to_insert() {
        let config = Config::default();
        assert_eq!(config.dictation.destination, "insert");
        assert_eq!(config.dictation.history_policy, "recent");
        assert_eq!(config.ui.dictation_hud_anchor, "top_center");
    }

    #[test]
    fn explicit_clipboard_destination_overrides_insert_default() {
        let config: Config = toml::from_str(
            r#"
[dictation]
destination = "clipboard"
"#,
        )
        .unwrap();

        assert_eq!(config.dictation.destination, "clipboard");
    }
}

#[cfg(test)]
mod sidecar_tristate_rejection_tests {
    use super::*;

    #[test]
    fn integer_value_is_rejected() {
        let result = toml::from_str::<Config>("[transcription]\nparakeet_sidecar_enabled = 0\n");
        assert!(result.is_err(), "integer must not silently coerce");
    }

    #[test]
    fn datetime_value_is_rejected() {
        let result =
            toml::from_str::<Config>("[transcription]\nparakeet_sidecar_enabled = 2026-06-10\n");
        assert!(result.is_err(), "datetime must not silently coerce");
    }

    #[test]
    fn unknown_string_is_rejected() {
        let result =
            toml::from_str::<Config>("[transcription]\nparakeet_sidecar_enabled = \"sometimes\"\n");
        assert!(result.is_err(), "unknown strings must error, not default");
    }
}
