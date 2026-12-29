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

/// Default backend setting for `engine = "transcribe"`.
pub const DEFAULT_TRANSCRIBE_BACKEND: &str = "auto";

/// Valid `[transcription].transcribe_backend` values for Phase 1.
pub const VALID_TRANSCRIBE_BACKENDS: &[&str] = &["auto", "metal", "cpu"];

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
    pub weights: CatalogFile,
    pub license_file: CatalogFile,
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
}

/// Phase 1 curated catalog (RFC 0010 Section 6.1).
///
/// Deliberately contains only verified, word-timestamp-capable models with
/// audited licenses. Arbitrary user-supplied GGUF paths are deferred until
/// untrusted-parser sandboxing exists.
pub const CATALOG: &[CatalogModel] = &[CatalogModel {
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
}];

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

/// Resolve the configured catalog model, falling back to `None` if an unknown
/// ID was configured (callers report an honest error and fall back to Whisper).
pub fn configured_catalog_model(config: &Config) -> Option<&'static CatalogModel> {
    catalog_model(&config.transcription.transcribe_model)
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
pub fn model_installed_fast(config: &Config, model: &CatalogModel) -> bool {
    let dir = model_generation_dir(config, model);
    let weights_ok = std::fs::metadata(dir.join(model.weights.filename))
        .map(|m| m.is_file() && m.len() == model.weights.bytes)
        .unwrap_or(false);
    let license_ok = std::fs::metadata(dir.join(model.license_file.filename))
        .map(|m| m.is_file() && m.len() == model.license_file.bytes)
        .unwrap_or(false);
    weights_ok && license_ok
}

/// Full cryptographic SHA-256 + exact-size verification of an installed catalog
/// model (weights + license file).
pub fn verify_installed_model_strict(
    config: &Config,
    model: &CatalogModel,
) -> Result<bool, String> {
    let dir = model_generation_dir(config, model);
    Ok(
        verify_file(&dir.join(model.weights.filename), &model.weights)?
            && verify_file(&dir.join(model.license_file.filename), &model.license_file)?,
    )
}

/// Whether `model` supports the requested language hint (`None` or `"auto"`
/// always fits). Parakeet v3 covers 25 European languages.
pub fn model_fits_language(model: &CatalogModel, language: Option<&str>) -> bool {
    let Some(lang) = language.map(str::trim).filter(|s| !s.is_empty()) else {
        return true;
    };
    if lang.eq_ignore_ascii_case("auto") {
        return true;
    }
    if model.id == DEFAULT_TRANSCRIBE_MODEL_ID {
        return crate::sherpa_engine::parakeet_v3_fits_language(Some(lang), "");
    }
    true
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

    let total_bytes = model.weights.bytes + model.license_file.bytes;
    on_progress(0, total_bytes);
    let weights_path = ensure_file_atomic(&dir, &model.weights, &mut fetch, &mut |done| {
        on_progress(done, total_bytes);
    })?;
    ensure_file_atomic(&dir, &model.license_file, &mut fetch, &mut |done| {
        on_progress(model.weights.bytes + done, total_bytes);
    })?;

    // Write attribution notice atomically.
    let notice_path = dir.join("ATTRIBUTION.txt");
    if !notice_path.is_file() {
        let mut tmp = tempfile::NamedTempFile::new_in(&dir)
            .map_err(|e| format!("stage ATTRIBUTION.txt: {e}"))?;
        tmp.write_all(model.attribution_notice.as_bytes())
            .map_err(|e| format!("write ATTRIBUTION.txt: {e}"))?;
        tmp.persist(&notice_path)
            .map_err(|e| format!("persist ATTRIBUTION.txt: {}", e.error))?;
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
        assert_eq!(model.hf_revision.len(), 40);
        assert_eq!(model.weights.sha256.len(), 64);
        assert_eq!(model.license_file.sha256.len(), 64);
        assert!(model_fits_language(model, None));
        assert!(model_fits_language(model, Some("en")));
        assert!(model_fits_language(model, Some("fr")));
        assert!(!model_fits_language(model, Some("ja")));
    }

    #[test]
    fn install_verifies_exact_size_sha256_and_writes_attribution() {
        let tmp = tempfile::tempdir().unwrap();
        let mut config = Config::default();
        config.transcription.model_path = tmp.path().to_path_buf();

        let weights_bytes = b"fake-gguf-payload";
        let license_bytes = b"CC-BY-4.0-test-license";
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

        let test_model = CatalogModel {
            id: "test-model",
            display_name: "Test Model",
            hf_repo: "example/test",
            hf_revision: "0123456789abcdef0123456789abcdef01234567",
            upstream_base_model: "example/base",
            license_id: "CC-BY-4.0",
            attribution_notice: "Test attribution\n",
            supports_word_timestamps: true,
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
        };

        // Bad SHA must fail and leave nothing persisted.
        let err = install_catalog_model_with_fetch(&config, &test_model, |name, _| {
            if name == "model.gguf" {
                Ok(Box::new(&b"corrupted-payload"[..]))
            } else {
                Ok(Box::new(&license_bytes[..]))
            }
        })
        .unwrap_err();
        assert!(err.contains("SHA-256 mismatch"), "unexpected err: {err}");
        assert!(!model_installed_fast(&config, &test_model));

        // Oversized stream must fail.
        let err = install_catalog_model_with_fetch(&config, &test_model, |name, _| {
            if name == "model.gguf" {
                Ok(Box::new(&b"fake-gguf-payload-EXTRA"[..]))
            } else {
                Ok(Box::new(&license_bytes[..]))
            }
        })
        .unwrap_err();
        assert!(err.contains("size mismatch"), "unexpected err: {err}");

        // Valid install succeeds, passes strict verify, reports progress, and writes ATTRIBUTION.txt.
        let mut seen = Vec::new();
        let path = install_catalog_model_with_fetch_and_progress(
            &config,
            &test_model,
            |name, _| {
                if name == "model.gguf" {
                    Ok(Box::new(&weights_bytes[..]))
                } else {
                    Ok(Box::new(&license_bytes[..]))
                }
            },
            &mut |done, total| seen.push((done, total)),
        )
        .unwrap();
        let expected_total = (weights_bytes.len() + license_bytes.len()) as u64;
        assert!(seen
            .iter()
            .any(|&(d, t)| d > 0 && d <= t && t == expected_total));
        assert_eq!(seen.last().copied(), Some((expected_total, expected_total)));
        assert!(path.is_file());
        assert!(model_installed_fast(&config, &test_model));
        assert!(verify_installed_model_strict(&config, &test_model).unwrap());
        assert!(model_generation_dir(&config, &test_model)
            .join("ATTRIBUTION.txt")
            .is_file());
    }

    #[test]
    fn backend_normalization_rejects_unknown_values() {
        assert_eq!(normalize_transcribe_backend("auto").unwrap(), "auto");
        assert_eq!(normalize_transcribe_backend("METAL").unwrap(), "metal");
        assert_eq!(normalize_transcribe_backend("cpu").unwrap(), "cpu");
        assert!(normalize_transcribe_backend("cuda").is_err());
    }
}
