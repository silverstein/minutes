//! Curated GGUF model catalog, immutable content-addressed storage, and
//! SHA-256-verified installation for `engine = "transcribe"` (RFC 0010).
//!
//! This module is always compiled (pure std + serde + sha2 + ureq, zero native
//! FFI) so `minutes setup`, health checks, and Settings can inspect catalog
//! metadata and verify installed models even on `--no-default-features` builds.
//!
//! # Immutability & mmap Safety (RFC 0010 Section 3.3)
//!
//! `transcribe.cpp` memory-maps GGUF weights by default. Truncating or
//! overwriting a mapped model file in place can terminate a worker with
//! `SIGBUS` (Unix) or `EXCEPTION_IN_PAGE_ERROR` (Windows). Every catalog model
//! therefore installs into an immutable, content-addressed directory:
//!
//! ```text
//! <model_path>/gguf/<model_id>/<sha256_prefix_12>/<filename>.gguf
//! ```
//!
//! Downloads stream into a temporary sibling file with a hard byte ceiling and
//! SHA-256 verification before atomic rename into place.

use crate::config::Config;
use fs2::FileExt;
use sha2::{Digest, Sha256};
use std::fs::File;
use std::io::{Read, Write};
use std::path::{Path, PathBuf};
use std::time::Duration;

/// Default verified Phase 1 GGUF model ID (Parakeet TDT 0.6B v3, CC BY 4.0).
pub const DEFAULT_TRANSCRIBE_MODEL_ID: &str = "parakeet-tdt-0.6b-v3-q8_0";

/// Default verified Phase 1.5 streaming dictation GGUF model ID
/// (Parakeet Unified EN 0.6B, NVIDIA Open Model License, dictation-only).
pub const DEFAULT_DICTATION_STREAM_MODEL_ID: &str = "parakeet-unified-en-0.6b-q8_0";

/// Candidate default streaming latency preset for `parakeet-unified-en-0.6b-q8_0`
/// (RFC 0011 Section 3.4; `70-1-0` is excluded due to upstream WER regression).
pub const DEFAULT_DICTATION_STREAM_PRESET: &str = "70-2-2";

/// Completion marker written atomically after all catalog artifacts (weights,
/// license, optional notice, and attribution) have been verified and persisted.
pub const MODEL_COMPLETE_MARKER: &str = ".complete";

/// Default backend setting for `engine = "transcribe"`.
pub const DEFAULT_TRANSCRIBE_BACKEND: &str = "auto";

/// Valid `[transcription].transcribe_backend` values for Phase 1.
pub const VALID_TRANSCRIBE_BACKENDS: &[&str] = &["auto", "metal", "cpu"];

/// The 25 European languages supported by `parakeet-tdt-0.6b-v3`.
pub const PARAKEET_V3_LANGUAGES: &[&str] = &[
    "bg", "hr", "cs", "da", "nl", "en", "et", "fi", "fr", "de", "el", "hu", "it", "lv", "lt", "mt",
    "pl", "pt", "ro", "ru", "sk", "sl", "es", "sv", "uk",
];

/// English-only language list for `parakeet-unified-en-0.6b-q8_0`.
pub const ENGLISH_ONLY_LANGUAGES: &[&str] = &["en"];

/// Curated streaming window presets for buffered streaming models.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct StreamPreset {
    pub name: &'static str,
    pub left_ms: i32,
    pub chunk_ms: i32,
    pub right_ms: i32,
    pub lookahead_ms: i32,
    pub is_default: bool,
}

/// Curated streaming presets for `parakeet-unified-en-0.6b-q8_0` (from upstream
/// `catalog/parakeet-unified-en-0.6b.json`). `70-1-0` is intentionally omitted
/// because upstream reports 5.76% F32 WER vs 1.64% for `70-2-2` (Astra P2-5).
pub const PARAKEET_UNIFIED_EN_PRESETS: &[StreamPreset] = &[
    StreamPreset {
        name: "70-1-1",
        left_ms: 5600,
        chunk_ms: 80,
        right_ms: 80,
        lookahead_ms: 160,
        is_default: false,
    },
    StreamPreset {
        name: "70-2-2",
        left_ms: 5600,
        chunk_ms: 160,
        right_ms: 160,
        lookahead_ms: 320,
        is_default: true,
    },
    StreamPreset {
        name: "70-2-4",
        left_ms: 5600,
        chunk_ms: 160,
        right_ms: 320,
        lookahead_ms: 480,
        is_default: false,
    },
    StreamPreset {
        name: "70-7-7",
        left_ms: 5600,
        chunk_ms: 560,
        right_ms: 560,
        lookahead_ms: 1120,
        is_default: false,
    },
    StreamPreset {
        name: "70-13-13",
        left_ms: 5600,
        chunk_ms: 1040,
        right_ms: 1040,
        lookahead_ms: 2080,
        is_default: false,
    },
];

/// Single pinned artifact file belonging to a curated GGUF catalog entry.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct CatalogFile {
    pub filename: &'static str,
    pub bytes: u64,
    pub sha256: &'static str,
}

/// Curated, license-verified GGUF model entry pinned to an immutable upstream
/// Hugging Face revision.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct CatalogModel {
    pub id: &'static str,
    pub display_name: &'static str,
    pub hf_repo: &'static str,
    pub hf_revision: &'static str,
    pub upstream_base_model: &'static str,
    pub license_id: &'static str,
    pub attribution_notice: &'static str,
    pub supports_word_timestamps: bool,
    pub allow_meeting: bool,
    pub allow_offline_dictation: bool,
    pub allow_streaming_dictation: bool,
    pub supports_streaming: bool,
    pub languages: &'static [&'static str],
    pub stream_presets: &'static [StreamPreset],
    pub weights: CatalogFile,
    pub license_file: CatalogFile,
    pub notice_file: Option<CatalogFile>,
}

impl CatalogModel {
    /// Immutable URL for a file pinned to `self.hf_revision`.
    pub fn file_url(&self, filename: &str) -> String {
        format!(
            "https://huggingface.co/{}/resolve/{}/{}",
            self.hf_repo, self.hf_revision, filename
        )
    }

    /// First 12 hex characters of the weights SHA-256, used as the immutable
    /// content-addressed generation directory name.
    pub fn content_generation(&self) -> &'static str {
        &self.weights.sha256[..12]
    }

    /// Total download size in bytes across weights, license, and optional notice.
    pub fn total_download_bytes(&self) -> u64 {
        self.weights
            .bytes
            .saturating_add(self.license_file.bytes)
            .saturating_add(self.notice_file.map_or(0, |n| n.bytes))
    }
}

/// Curated catalog (RFC 0010 Section 6.1, RFC 0011 Section 2.1).
///
/// Deliberately contains only pinned models with audited licenses and explicit
/// surface eligibility. Arbitrary user-supplied GGUF paths remain deferred until
/// untrusted-parser sandboxing exists.
pub const CATALOG: &[CatalogModel] = &[
    CatalogModel {
        id: DEFAULT_TRANSCRIBE_MODEL_ID,
        display_name: "Parakeet TDT 0.6B v3 (Q8_0 GGUF)",
        hf_repo: "handy-computer/parakeet-tdt-0.6b-v3-gguf",
        hf_revision: "d8d8c32cb2017c57e5307767343e97870f8a7f53",
        upstream_base_model: "nvidia/parakeet-tdt-0.6b-v3",
        license_id: "CC-BY-4.0",
        attribution_notice: "Model: Parakeet TDT 0.6B v3 (Q8_0 GGUF)\n\
Upstream base model: nvidia/parakeet-tdt-0.6b-v3 (NVIDIA Corporation)\n\
GGUF conversion: handy-computer/parakeet-tdt-0.6b-v3-gguf @ d8d8c32cb2017c57e5307767343e97870f8a7f53\n\
License: Creative Commons Attribution 4.0 International (CC BY 4.0)\n\
See the sibling LICENSE file for full license text.\n",
        supports_word_timestamps: true,
        allow_meeting: true,
        allow_offline_dictation: true,
        allow_streaming_dictation: false,
        supports_streaming: false,
        languages: PARAKEET_V3_LANGUAGES,
        stream_presets: &[],
        weights: CatalogFile {
            filename: "parakeet-tdt-0.6b-v3-Q8_0.gguf",
            bytes: 739_508_576,
            sha256: "5859f77944efcd8eafa23a6350731960b2b55b2203df51f319665c807d802cc7",
        },
        license_file: CatalogFile {
            filename: "LICENSE",
            bytes: 18_657,
            sha256: "9ba9550ad48438d0836ddab3da480b3b69ffa0aac7b7878b5a0039e7ab429411",
        },
        notice_file: None,
    },
    CatalogModel {
        id: DEFAULT_DICTATION_STREAM_MODEL_ID,
        display_name: "Parakeet Unified EN 0.6B (Q8_0 GGUF)",
        hf_repo: "handy-computer/parakeet-unified-en-0.6b-gguf",
        hf_revision: "843b1b175ace04f5a89d379c79e2518c0d065b25",
        upstream_base_model: "nvidia/parakeet-unified-en-0.6b",
        license_id: "NVIDIA-Open-Model-License",
        attribution_notice: "Licensed by NVIDIA Corporation under the NVIDIA Open Model License\n\
Model: Parakeet Unified EN 0.6B (Q8_0 GGUF)\n\
Upstream base model: nvidia/parakeet-unified-en-0.6b @ d4ac992 (NVIDIA Corporation)\n\
GGUF conversion: handy-computer/parakeet-unified-en-0.6b-gguf @ 843b1b175ace04f5a89d379c79e2518c0d065b25\n\
License: NVIDIA Open Model License Agreement (October 24, 2025)\n\
Trustworthy AI terms: https://www.nvidia.com/en-us/agreements/trustworthy-ai/terms/\n\
See the sibling LICENSE and NOTICE files for full license text and modification disclosure.\n",
        supports_word_timestamps: false,
        allow_meeting: false,
        allow_offline_dictation: true,
        allow_streaming_dictation: true,
        supports_streaming: true,
        languages: ENGLISH_ONLY_LANGUAGES,
        stream_presets: PARAKEET_UNIFIED_EN_PRESETS,
        weights: CatalogFile {
            filename: "parakeet-unified-en-0.6b-Q8_0.gguf",
            bytes: 731_357_568,
            sha256: "4b50b6dd862bf6e346929aaf4f5eaacec003bfa3f56462d6c874b41ef2f38795",
        },
        license_file: CatalogFile {
            filename: "LICENSE",
            bytes: 10_597,
            sha256: "99d771ff4869fcddca4907a360e04d4c0a4627dcdc0d74f6618acabe64da5e75",
        },
        notice_file: Some(CatalogFile {
            filename: "NOTICE",
            bytes: 472,
            sha256: "7ba185c5fee7bce29bf44ced41a7baa5bdd4393a6f394cd1d11bada44956b3a2",
        }),
    },
];

/// Look up a curated catalog model by ID (case-insensitive).
pub fn catalog_model(id: &str) -> Option<&'static CatalogModel> {
    let trimmed = id.trim();
    let target = if trimmed.is_empty() {
        DEFAULT_TRANSCRIBE_MODEL_ID
    } else {
        trimmed
    };
    CATALOG.iter().find(|m| m.id.eq_ignore_ascii_case(target))
}

/// Resolve the configured catalog model for meeting transcription.
/// Rejects dictation-only entries (such as `parakeet-unified-en-0.6b-q8_0`)
/// where `allow_meeting == false` (RFC 0011, Astra P1-11).
pub fn configured_meeting_catalog_model(config: &Config) -> Option<&'static CatalogModel> {
    catalog_model(&config.transcription.transcribe_model).filter(|m| m.allow_meeting)
}

/// Resolve the configured catalog model for meeting paths (delegates to
/// [`configured_meeting_catalog_model`] so dictation-only models can never leak
/// into meeting transcription, health, or checkpoints).
pub fn configured_catalog_model(config: &Config) -> Option<&'static CatalogModel> {
    configured_meeting_catalog_model(config)
}

/// Look up a curated catalog model allowed for dictation (offline or streaming).
pub fn catalog_model_for_dictation(id: &str) -> Option<&'static CatalogModel> {
    let trimmed = id.trim();
    let target = if trimmed.is_empty() {
        DEFAULT_DICTATION_STREAM_MODEL_ID
    } else {
        trimmed
    };
    CATALOG.iter().find(|m| {
        m.id.eq_ignore_ascii_case(target)
            && (m.allow_offline_dictation || m.allow_streaming_dictation)
    })
}

/// Resolve a named streaming preset on `model` (`None`/empty selects the
/// model's default preset). Rejects unknown or excluded presets such as
/// `70-1-0` (Astra P2-5).
pub fn resolve_stream_preset(
    model: &CatalogModel,
    preset_name: Option<&str>,
) -> Result<&'static StreamPreset, String> {
    if !model.supports_streaming || model.stream_presets.is_empty() {
        return Err(format!("model '{}' does not support streaming", model.id));
    }
    let trimmed = preset_name.map(str::trim).unwrap_or("");
    if trimmed.is_empty() {
        return model
            .stream_presets
            .iter()
            .find(|p| p.is_default)
            .or_else(|| model.stream_presets.first())
            .ok_or_else(|| format!("model '{}' has no streaming presets", model.id));
    }
    model
        .stream_presets
        .iter()
        .find(|p| p.name.eq_ignore_ascii_case(trimmed))
        .ok_or_else(|| {
            let valid = model
                .stream_presets
                .iter()
                .map(|p| p.name)
                .collect::<Vec<_>>()
                .join(", ");
            format!(
                "unsupported streaming preset '{trimmed}' for '{}'; expected one of: {valid}",
                model.id
            )
        })
}

/// Root directory storing immutable GGUF model generations: `<model_path>/gguf/`.
pub fn gguf_root(config: &Config) -> PathBuf {
    config.transcription.model_path.join("gguf")
}

/// Content-addressed immutable directory for a specific catalog model revision.
pub fn model_generation_dir(config: &Config, model: &CatalogModel) -> PathBuf {
    gguf_root(config)
        .join(model.id)
        .join(model.content_generation())
}

/// Full path to the immutable GGUF weights file for a catalog model.
pub fn model_weights_path(config: &Config, model: &CatalogModel) -> PathBuf {
    model_generation_dir(config, model).join(model.weights.filename)
}

/// Fast metadata check (existence + exact byte size) without hashing 740 MB on
/// every preflight/health check. Full SHA-256 verification runs at install time
/// and via [`verify_installed_model_strict`].
///
/// Models requiring a `NOTICE` file (e.g., NVIDIA Open Model License) also
/// require both the pinned `NOTICE` file and the atomic `.complete` marker
/// written at the end of installation (RFC 0011, Astra P2-3).
pub fn model_installed_fast(config: &Config, model: &CatalogModel) -> bool {
    let dir = model_generation_dir(config, model);
    let weights_ok = std::fs::metadata(dir.join(model.weights.filename))
        .map(|m| m.is_file() && m.len() == model.weights.bytes)
        .unwrap_or(false);
    let license_ok = std::fs::metadata(dir.join(model.license_file.filename))
        .map(|m| m.is_file() && m.len() == model.license_file.bytes)
        .unwrap_or(false);
    let notice_ok = match model.notice_file {
        Some(spec) => {
            let has_notice = std::fs::metadata(dir.join(spec.filename))
                .map(|m| m.is_file() && m.len() == spec.bytes)
                .unwrap_or(false);
            let has_complete = dir.join(MODEL_COMPLETE_MARKER).is_file();
            has_notice && has_complete
        }
        None => true,
    };
    weights_ok && license_ok && notice_ok
}

/// Full cryptographic SHA-256 + exact-size verification of an installed catalog
/// model (weights, license file, and optional notice file).
pub fn verify_installed_model_strict(
    config: &Config,
    model: &CatalogModel,
) -> Result<bool, String> {
    let dir = model_generation_dir(config, model);
    let weights_ok = verify_file(&dir.join(model.weights.filename), &model.weights)?;
    let license_ok = verify_file(&dir.join(model.license_file.filename), &model.license_file)?;
    let notice_ok = match model.notice_file {
        Some(spec) => {
            verify_file(&dir.join(spec.filename), &spec)?
                && dir.join(MODEL_COMPLETE_MARKER).is_file()
        }
        None => true,
    };
    Ok(weights_ok && license_ok && notice_ok)
}

fn primary_language_subtag(raw: &str) -> String {
    raw.trim()
        .split(['-', '_'])
        .next()
        .unwrap_or("")
        .to_ascii_lowercase()
}

/// Whether `model` supports the requested language hint (`None`, `""`, or
/// `"auto"` always fits). Checks `model.languages` for EVERY catalog entry so
/// English-only models never bypass language gating (RFC 0011, Astra P1-11).
pub fn model_fits_language(model: &CatalogModel, language: Option<&str>) -> bool {
    let Some(lang) = language.map(str::trim).filter(|s| !s.is_empty()) else {
        return true;
    };
    if lang.eq_ignore_ascii_case("auto") {
        return true;
    }
    let lowered = lang.to_ascii_lowercase();
    let primary = primary_language_subtag(lang);
    model.languages.iter().any(|allowed| {
        allowed.eq_ignore_ascii_case(&lowered) || allowed.eq_ignore_ascii_case(&primary)
    })
}

/// Normalize a host language tag into the bare BCP-47 string expected by
/// `transcribe.cpp` (`None` / `""` / `"auto"` -> `Ok(None)`, `"en-US"` ->
/// `Ok(Some("en"))`, unsupported language -> `Err(...)`) (Astra P1-11).
pub fn normalize_native_language_hint(
    model: &CatalogModel,
    language: Option<&str>,
) -> Result<Option<String>, String> {
    let Some(lang) = language.map(str::trim).filter(|s| !s.is_empty()) else {
        return Ok(None);
    };
    if lang.eq_ignore_ascii_case("auto") {
        return Ok(None);
    }
    let lowered = lang.to_ascii_lowercase();
    if let Some(exact) = model
        .languages
        .iter()
        .find(|allowed| allowed.eq_ignore_ascii_case(&lowered))
    {
        return Ok(Some((*exact).to_string()));
    }
    let primary = primary_language_subtag(lang);
    if let Some(matched) = model
        .languages
        .iter()
        .find(|allowed| allowed.eq_ignore_ascii_case(&primary))
    {
        return Ok(Some((*matched).to_string()));
    }
    Err(format!(
        "language '{lang}' is not supported by model '{}' (supported: {})",
        model.id,
        model.languages.join(", ")
    ))
}

/// Verify that `weights_path` is a regular file whose exact byte length and
/// cryptographic SHA-256 match the pinned catalog entry for `model_id` and
/// `expected_sha256`. Called immediately before native GGUF loading so a
/// same-size tampered file cannot reach `transcribe.cpp` (RFC 0010, Astra P0 #4).
pub fn verify_catalog_weights_file(
    model_id: &str,
    expected_sha256: &str,
    weights_path: &Path,
) -> Result<&'static CatalogModel, String> {
    let model = catalog_model(model_id).ok_or_else(|| {
        format!("refusing to load unverified model_id '{model_id}' outside pinned catalog")
    })?;
    if !model
        .weights
        .sha256
        .eq_ignore_ascii_case(expected_sha256.trim())
    {
        return Err(format!(
            "catalog SHA-256 mismatch for '{}': requested '{}', pinned '{}'",
            model.id, expected_sha256, model.weights.sha256
        ));
    }
    let canonical = std::fs::canonicalize(weights_path)
        .map_err(|e| format!("resolve model weights {}: {e}", weights_path.display()))?;
    let meta = std::fs::metadata(&canonical)
        .map_err(|e| format!("stat model weights {}: {e}", canonical.display()))?;
    if !meta.is_file() {
        return Err(format!(
            "model weights path is not a regular file: {}",
            canonical.display()
        ));
    }
    if !verify_file(&canonical, &model.weights)? {
        return Err(format!(
            "model weights SHA-256 verification failed for {} (expected {} bytes, sha256 {})",
            canonical.display(),
            model.weights.bytes,
            model.weights.sha256
        ));
    }
    Ok(model)
}

/// Whether `config.transcription.transcribe_backend` is syntactically valid for Phase 1.
pub fn normalize_transcribe_backend(raw: &str) -> Result<&'static str, String> {
    let trimmed = raw.trim();
    if trimmed.is_empty() || trimmed.eq_ignore_ascii_case("auto") {
        return Ok("auto");
    }
    if trimmed.eq_ignore_ascii_case("metal") {
        return Ok("metal");
    }
    if trimmed.eq_ignore_ascii_case("cpu") {
        return Ok("cpu");
    }
    Err(format!(
        "unsupported transcribe_backend '{trimmed}'; expected one of: {}",
        VALID_TRANSCRIBE_BACKENDS.join(", ")
    ))
}

/// Whether `transcribe_backend` is valid AND supported on this target platform.
/// Rejects `"metal"` on non-Apple-Silicon hosts so health, settings, and
/// dispatch never claim a CPU-only host can run Metal (Astra P2 #16).
pub fn backend_supported_on_this_platform(raw: &str) -> Result<&'static str, String> {
    let normalized = normalize_transcribe_backend(raw)?;
    if normalized == "metal" && !(cfg!(target_os = "macos") && cfg!(target_arch = "aarch64")) {
        return Err(
            "transcribe_backend 'metal' requires Apple Silicon macOS; use 'auto' or 'cpu' on this platform"
                .to_string(),
        );
    }
    Ok(normalized)
}

/// Verify a single file matches its pinned exact byte size and SHA-256 digest.
pub fn verify_file(path: &Path, spec: &CatalogFile) -> Result<bool, String> {
    let mut file = match File::open(path) {
        Ok(f) => f,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(false),
        Err(e) => return Err(format!("open {}: {e}", path.display())),
    };
    let len = file
        .metadata()
        .map_err(|e| format!("stat {}: {e}", path.display()))?
        .len();
    if len != spec.bytes {
        return Ok(false);
    }
    let digest = sha256_reader(&mut file).map_err(|e| format!("hash {}: {e}", path.display()))?;
    Ok(digest == spec.sha256)
}

/// Compute lowercase hex SHA-256 of any `Read` stream.
pub fn sha256_reader(reader: &mut impl Read) -> std::io::Result<String> {
    let mut hasher = Sha256::new();
    let mut buf = [0u8; 64 * 1024];
    loop {
        let n = reader.read(&mut buf)?;
        if n == 0 {
            break;
        }
        hasher.update(&buf[..n]);
    }
    Ok(format!("{:x}", hasher.finalize()))
}

/// Compute lowercase hex SHA-256 of a file on disk.
pub fn sha256_file(path: &Path) -> Result<String, String> {
    let mut file = File::open(path).map_err(|e| format!("open {}: {e}", path.display()))?;
    sha256_reader(&mut file).map_err(|e| format!("hash {}: {e}", path.display()))
}

fn ensure_file_atomic(
    dir: &Path,
    spec: &CatalogFile,
    fetch: &mut impl FnMut(&str, u64) -> Result<Box<dyn Read>, String>,
    on_progress: &mut dyn FnMut(u64),
) -> Result<PathBuf, String> {
    let dest = dir.join(spec.filename);
    if verify_file(&dest, spec)? {
        on_progress(spec.bytes);
        return Ok(dest);
    }

    let mut staging =
        tempfile::NamedTempFile::new_in(dir).map_err(|e| format!("stage temp file: {e}"))?;
    let mut reader = fetch(spec.filename, spec.bytes)?;

    // Bound bytes copied even if Content-Length is missing or lied about.
    let mut hasher = Sha256::new();
    let mut copied: u64 = 0;
    let mut buf = [0u8; 64 * 1024];
    loop {
        let remaining = spec.bytes.saturating_sub(copied);
        let to_read = (remaining as usize).min(buf.len());
        if to_read == 0 {
            break;
        }
        let n = reader
            .read(&mut buf[..to_read])
            .map_err(|e| format!("read {}: {e}", spec.filename))?;
        if n == 0 {
            break;
        }
        staging
            .as_file_mut()
            .write_all(&buf[..n])
            .map_err(|e| format!("write {}: {e}", spec.filename))?;
        hasher.update(&buf[..n]);
        copied += n as u64;
        on_progress(copied);
    }

    // Check for extra trailing byte beyond exact expected length.
    let mut extra = [0u8; 1];
    let has_trailing = reader
        .read(&mut extra)
        .map_err(|e| format!("read EOF check {}: {e}", spec.filename))?
        != 0;
    if copied != spec.bytes || has_trailing {
        return Err(format!(
            "{} size mismatch: expected {} bytes, got {}{}",
            spec.filename,
            spec.bytes,
            copied,
            if has_trailing { "+" } else { "" }
        ));
    }

    let actual_sha = format!("{:x}", hasher.finalize());
    if actual_sha != spec.sha256 {
        return Err(format!(
            "{} SHA-256 mismatch: expected {}, got {}",
            spec.filename, spec.sha256, actual_sha
        ));
    }

    staging
        .as_file_mut()
        .sync_all()
        .map_err(|e| format!("sync {}: {e}", spec.filename))?;

    // Persist into the immutable content-addressed directory without ever
    // truncating a pre-existing valid file in place.
    staging
        .persist(&dest)
        .map_err(|e| format!("persist {}: {}", dest.display(), e.error))?;
    Ok(dest)
}

/// Install a curated catalog model into its immutable content-addressed
/// directory using an injected fetcher (for deterministic unit tests).
pub fn install_catalog_model_with_fetch(
    config: &Config,
    model: &CatalogModel,
    fetch: impl FnMut(&str, u64) -> Result<Box<dyn Read>, String>,
) -> Result<PathBuf, String> {
    install_catalog_model_with_fetch_and_progress(config, model, fetch, &mut |_, _| {})
}

/// Install a curated catalog model using an injected fetcher, reporting
/// cumulative `(done, total)` bytes across weights and license files.
pub fn install_catalog_model_with_fetch_and_progress(
    config: &Config,
    model: &CatalogModel,
    mut fetch: impl FnMut(&str, u64) -> Result<Box<dyn Read>, String>,
    on_progress: &mut dyn FnMut(u64, u64),
) -> Result<PathBuf, String> {
    let dir = model_generation_dir(config, model);
    std::fs::create_dir_all(&dir).map_err(|e| format!("create {}: {e}", dir.display()))?;

    let lock_path = gguf_root(config).join(format!(".{}.install.lock", model.id));
    let lock_file = File::create(&lock_path)
        .map_err(|e| format!("create lock {}: {e}", lock_path.display()))?;
    lock_file
        .lock_exclusive()
        .map_err(|e| format!("lock {}: {e}", lock_path.display()))?;

    let total_bytes = model.total_download_bytes();
    on_progress(0, total_bytes);
    let weights_path = ensure_file_atomic(&dir, &model.weights, &mut fetch, &mut |done| {
        on_progress(done, total_bytes);
    })?;
    let mut base = model.weights.bytes;
    ensure_file_atomic(&dir, &model.license_file, &mut fetch, &mut |done| {
        on_progress(base + done, total_bytes);
    })?;
    base += model.license_file.bytes;
    if let Some(ref notice_spec) = model.notice_file {
        ensure_file_atomic(&dir, notice_spec, &mut fetch, &mut |done| {
            on_progress(base + done, total_bytes);
        })?;
    }

    // Write attribution notice atomically.
    let attribution_path = dir.join("ATTRIBUTION.txt");
    if !attribution_path.is_file() {
        let mut tmp = tempfile::NamedTempFile::new_in(&dir)
            .map_err(|e| format!("stage ATTRIBUTION.txt: {e}"))?;
        tmp.write_all(model.attribution_notice.as_bytes())
            .map_err(|e| format!("write ATTRIBUTION.txt: {e}"))?;
        tmp.as_file_mut()
            .sync_all()
            .map_err(|e| format!("sync ATTRIBUTION.txt: {e}"))?;
        tmp.persist(&attribution_path)
            .map_err(|e| format!("persist ATTRIBUTION.txt: {}", e.error))?;
    }

    // Publish completion marker ONLY after weights, license, optional notice,
    // and attribution have all verified and persisted cleanly (Astra P2-3).
    let complete_path = dir.join(MODEL_COMPLETE_MARKER);
    if !complete_path.is_file() {
        let mut tmp = tempfile::NamedTempFile::new_in(&dir)
            .map_err(|e| format!("stage {MODEL_COMPLETE_MARKER}: {e}"))?;
        let marker = format!(
            "model_id={}\nhf_revision={}\nweights_sha256={}\n",
            model.id, model.hf_revision, model.weights.sha256
        );
        tmp.write_all(marker.as_bytes())
            .map_err(|e| format!("write {MODEL_COMPLETE_MARKER}: {e}"))?;
        tmp.as_file_mut()
            .sync_all()
            .map_err(|e| format!("sync {MODEL_COMPLETE_MARKER}: {e}"))?;
        tmp.persist(&complete_path)
            .map_err(|e| format!("persist {MODEL_COMPLETE_MARKER}: {}", e.error))?;
    }

    let _ = lock_file.unlock();
    Ok(weights_path)
}

/// Download and verify a curated catalog model from its pinned immutable
/// Hugging Face commit over HTTPS.
pub fn install_catalog_model(config: &Config, model: &CatalogModel) -> Result<PathBuf, String> {
    install_catalog_model_with_progress(config, model, &mut |_, _| {})
}

/// Download and verify a curated catalog model over HTTPS while reporting
/// cumulative `(done, total)` bytes across weights and license files.
pub fn install_catalog_model_with_progress(
    config: &Config,
    model: &CatalogModel,
    on_progress: &mut dyn FnMut(u64, u64),
) -> Result<PathBuf, String> {
    let agent = ureq::Agent::config_builder()
        .timeout_connect(Some(Duration::from_secs(30)))
        .timeout_recv_body(Some(Duration::from_secs(30 * 60)))
        .build()
        .new_agent();

    install_catalog_model_with_fetch_and_progress(
        config,
        model,
        |filename, expected_bytes| {
            let url = model.file_url(filename);
            let resp = agent
                .get(&url)
                .call()
                .map_err(|e| format!("download {url}: {e}"))?;
            if let Some(cl) = resp
                .headers()
                .get("content-length")
                .and_then(|v| v.to_str().ok())
                .and_then(|s| s.parse::<u64>().ok())
            {
                if cl != expected_bytes {
                    return Err(format!(
                        "{filename} Content-Length mismatch: server advertised {cl} bytes, expected {expected_bytes}"
                    ));
                }
            }
            Ok(Box::new(resp.into_body().into_reader()))
        },
        on_progress,
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn default_catalog_model_is_pinned_and_cc_by_4() {
        let model = catalog_model(DEFAULT_TRANSCRIBE_MODEL_ID).expect("default model in catalog");
        assert_eq!(model.license_id, "CC-BY-4.0");
        assert!(model.supports_word_timestamps);
        assert!(model.allow_meeting);
        assert!(model.allow_offline_dictation);
        assert!(!model.allow_streaming_dictation);
        assert!(!model.supports_streaming);
        assert_eq!(model.languages.len(), 25);
        assert_eq!(model.hf_revision.len(), 40);
        assert_eq!(model.weights.sha256.len(), 64);
        assert_eq!(model.license_file.sha256.len(), 64);
        assert!(model_fits_language(model, None));
        assert!(model_fits_language(model, Some("en")));
        assert!(model_fits_language(model, Some("en-US")));
        assert!(model_fits_language(model, Some("fr")));
        assert!(!model_fits_language(model, Some("ja")));
    }

    #[test]
    fn unified_en_catalog_entry_is_dictation_only_and_english_gated() {
        let model = catalog_model_for_dictation(DEFAULT_DICTATION_STREAM_MODEL_ID)
            .expect("unified EN model in catalog");
        assert_eq!(model.license_id, "NVIDIA-Open-Model-License");
        assert!(!model.allow_meeting);
        assert!(model.allow_offline_dictation);
        assert!(model.allow_streaming_dictation);
        assert!(model.supports_streaming);
        assert!(!model.supports_word_timestamps);
        assert_eq!(model.languages, &["en"]);
        assert_eq!(model.hf_revision.len(), 40);
        assert_eq!(model.weights.sha256.len(), 64);
        assert_eq!(model.license_file.sha256.len(), 64);
        let notice = model
            .notice_file
            .expect("NVIDIA model requires NOTICE file");
        assert_eq!(notice.filename, "NOTICE");
        assert_eq!(notice.sha256.len(), 64);
        assert!(model
            .attribution_notice
            .contains("Licensed by NVIDIA Corporation under the NVIDIA Open Model License"));
        assert_eq!(model.total_download_bytes(), 731_357_568 + 10_597 + 472);

        // Must NEVER leak into meeting selection.
        let mut cfg = Config::default();
        cfg.transcription.transcribe_model = DEFAULT_DICTATION_STREAM_MODEL_ID.to_string();
        assert!(configured_meeting_catalog_model(&cfg).is_none());
        assert!(configured_catalog_model(&cfg).is_none());

        // Language gating & bare BCP-47 normalization.
        assert!(model_fits_language(model, None));
        assert!(model_fits_language(model, Some("auto")));
        assert!(model_fits_language(model, Some("en")));
        assert!(model_fits_language(model, Some("en-US")));
        assert!(model_fits_language(model, Some("EN_gb")));
        assert!(!model_fits_language(model, Some("fr")));
        assert!(!model_fits_language(model, Some("es")));
        assert!(!model_fits_language(model, Some("ja")));

        assert_eq!(normalize_native_language_hint(model, None).unwrap(), None);
        assert_eq!(
            normalize_native_language_hint(model, Some("auto")).unwrap(),
            None
        );
        assert_eq!(
            normalize_native_language_hint(model, Some("en-US")).unwrap(),
            Some("en".to_string())
        );
        assert!(normalize_native_language_hint(model, Some("de")).is_err());

        // Preset validation: 70-2-2 is default, 70-1-0 is excluded.
        assert_eq!(
            resolve_stream_preset(model, None).unwrap().name,
            DEFAULT_DICTATION_STREAM_PRESET
        );
        assert_eq!(
            resolve_stream_preset(model, Some("70-7-7"))
                .unwrap()
                .lookahead_ms,
            1120
        );
        assert!(resolve_stream_preset(model, Some("70-1-0")).is_err());
    }

    #[test]
    fn install_verifies_exact_size_sha256_and_writes_attribution() {
        let tmp = tempfile::tempdir().unwrap();
        let mut config = Config::default();
        config.transcription.model_path = tmp.path().to_path_buf();

        let weights_bytes = b"fake-gguf-payload";
        let license_bytes = b"NVIDIA-Open-Model-License-test";
        let notice_bytes = b"Licensed by NVIDIA Corporation under the NVIDIA Open Model License\n";
        let weights_sha = Box::leak(
            sha256_reader(&mut &weights_bytes[..])
                .unwrap()
                .into_boxed_str(),
        );
        let license_sha = Box::leak(
            sha256_reader(&mut &license_bytes[..])
                .unwrap()
                .into_boxed_str(),
        );
        let notice_sha = Box::leak(
            sha256_reader(&mut &notice_bytes[..])
                .unwrap()
                .into_boxed_str(),
        );

        let test_model = CatalogModel {
            id: "test-model",
            display_name: "Test Model",
            hf_repo: "example/test",
            hf_revision: "0123456789abcdef0123456789abcdef01234567",
            upstream_base_model: "example/base",
            license_id: "NVIDIA-Open-Model-License",
            attribution_notice: "Test attribution\n",
            supports_word_timestamps: false,
            allow_meeting: false,
            allow_offline_dictation: true,
            allow_streaming_dictation: true,
            supports_streaming: true,
            languages: ENGLISH_ONLY_LANGUAGES,
            stream_presets: PARAKEET_UNIFIED_EN_PRESETS,
            weights: CatalogFile {
                filename: "model.gguf",
                bytes: weights_bytes.len() as u64,
                sha256: weights_sha,
            },
            license_file: CatalogFile {
                filename: "LICENSE",
                bytes: license_bytes.len() as u64,
                sha256: license_sha,
            },
            notice_file: Some(CatalogFile {
                filename: "NOTICE",
                bytes: notice_bytes.len() as u64,
                sha256: notice_sha,
            }),
        };

        // Bad SHA must fail and leave nothing persisted.
        let err = install_catalog_model_with_fetch(&config, &test_model, |name, _| match name {
            "model.gguf" => Ok(Box::new(&b"corrupted-payload"[..])),
            "LICENSE" => Ok(Box::new(&license_bytes[..])),
            _ => Ok(Box::new(&notice_bytes[..])),
        })
        .unwrap_err();
        assert!(err.contains("SHA-256 mismatch"), "unexpected err: {err}");
        assert!(!model_installed_fast(&config, &test_model));

        // Oversized stream must fail before persisting model.gguf.
        let err = install_catalog_model_with_fetch(&config, &test_model, |name, _| match name {
            "model.gguf" => Ok(Box::new(&b"fake-gguf-payload-EXTRA"[..])),
            "LICENSE" => Ok(Box::new(&license_bytes[..])),
            _ => Ok(Box::new(&notice_bytes[..])),
        })
        .unwrap_err();
        assert!(err.contains("size mismatch"), "unexpected err: {err}");

        // Bad NOTICE must fail and leave model incomplete (no .complete marker).
        let err = install_catalog_model_with_fetch(&config, &test_model, |name, _| match name {
            "model.gguf" => Ok(Box::new(&weights_bytes[..])),
            "LICENSE" => Ok(Box::new(&license_bytes[..])),
            _ => Ok(Box::new(&b"bad-notice"[..])),
        })
        .unwrap_err();
        assert!(err.contains("size mismatch") || err.contains("SHA-256 mismatch"));
        assert!(!model_installed_fast(&config, &test_model));
        assert!(!model_generation_dir(&config, &test_model)
            .join(MODEL_COMPLETE_MARKER)
            .is_file());

        // Valid install succeeds, passes strict verify, reports progress across
        // weights + LICENSE + NOTICE, and writes ATTRIBUTION.txt + .complete.
        let mut seen = Vec::new();
        let path = install_catalog_model_with_fetch_and_progress(
            &config,
            &test_model,
            |name, _| match name {
                "model.gguf" => Ok(Box::new(&weights_bytes[..])),
                "LICENSE" => Ok(Box::new(&license_bytes[..])),
                _ => Ok(Box::new(&notice_bytes[..])),
            },
            &mut |done, total| seen.push((done, total)),
        )
        .unwrap();
        let expected_total =
            (weights_bytes.len() + license_bytes.len() + notice_bytes.len()) as u64;
        assert!(seen
            .iter()
            .any(|&(d, t)| d > 0 && d <= t && t == expected_total));
        assert_eq!(seen.last().copied(), Some((expected_total, expected_total)));
        assert!(path.is_file());
        assert!(model_installed_fast(&config, &test_model));
        assert!(verify_installed_model_strict(&config, &test_model).unwrap());
        let dir = model_generation_dir(&config, &test_model);
        assert!(dir.join("ATTRIBUTION.txt").is_file());
        assert!(dir.join("NOTICE").is_file());
        assert!(dir.join(MODEL_COMPLETE_MARKER).is_file());
    }

    #[test]
    fn backend_normalization_rejects_unknown_values() {
        assert_eq!(normalize_transcribe_backend("auto").unwrap(), "auto");
        assert_eq!(normalize_transcribe_backend("METAL").unwrap(), "metal");
        assert_eq!(normalize_transcribe_backend("cpu").unwrap(), "cpu");
        assert!(normalize_transcribe_backend("cuda").is_err());
    }
}
