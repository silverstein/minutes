//! Curated multilingual model catalog, immutable content-addressed storage,
//! and SHA-256-verified `.gz` installation for `engine = "tinyasr"` (RFC 0012).
//!
//! This module is always compiled (pure Rust + std + serde + sha2 + flate2 + ureq,
//! zero `unsafe`, zero native FFI) so `minutes setup`, health checks, and Settings
//! can inspect catalog metadata and verify installed packs even on
//! `--no-default-features` builds.
//!
//! # Immutability & Failure Isolation
//!
//! Every pack and shared artifact installs into an immutable directory keyed
//! by the first 12 hex characters of the pinned upstream `.gz` SHA-256 digest:
//!
//! ```text
//! <model_path>/tinyasr/packs/<pack_id>/<gz_sha12>/<pack_id>.tzf
//! <model_path>/tinyasr/shared/<vad_sha12>/silero_vad.onnx
//! <model_path>/tinyasr/shared/<vad_sha12>/tinylid.bin
//! ```
//!
//! Downloads stream into a temporary sibling file with a hard byte ceiling and
//! SHA-256 verification before decompressing via pure-Rust `flate2` (also with
//! a hard output ceiling), calling `sync_all`, and atomically renaming into
//! place.

use crate::config::Config;
use fs2::FileExt;
use sha2::{Digest, Sha256};
use std::fs::File;
use std::io::{Read, Write};
use std::path::{Path, PathBuf};
use std::time::Duration;

/// Pinned upstream Hugging Face commit for `TelegramMessenger/TinyASR` (Apache-2.0).
pub const TINYASR_HF_REPO: &str = "TelegramMessenger/TinyASR";
pub const TINYASR_HF_REV: &str = "a0af25f631486ab93cc7dcc692123e968d31830d";
pub const TINYASR_LICENSE_ID: &str = "Apache-2.0";

/// Default opt-in TinyASR pack ID. `en-es-it-pt` is the safest English default
/// in M4 Max evaluations (covers `en`, `es`, `it`, `pt` in ~31 MiB).
pub const DEFAULT_TINYASR_PACK_ID: &str = "en-es-it-pt";

/// Completion marker written atomically after all artifacts in a generation
/// directory have been verified and persisted.
pub const MODEL_COMPLETE_MARKER: &str = ".complete";

/// Environment variable overriding worker binary discovery.
pub const WORKER_BIN_ENV: &str = "MINUTES_TINYASR_WORKER";

/// Worker executable basename (without `.exe`).
pub const WORKER_BIN_BASENAME: &str = "minutes-tinyasr-worker";

/// Maximum allowed decompressed pack size (safety bound against gzip bombs).
pub const MAX_RAW_PACK_BYTES: u64 = 96 * 1024 * 1024;

/// Maximum allowed decompressed Silero VAD ONNX size.
pub const MAX_RAW_VAD_BYTES: u64 = 8 * 1024 * 1024;

/// Maximum allowed decompressed TinyLID model size.
pub const MAX_RAW_LID_BYTES: u64 = 16 * 1024 * 1024;

/// Single pinned gzip-compressed artifact in the TinyASR Hugging Face repo.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct GzArtifact {
    pub repo_path: &'static str,
    pub raw_filename: &'static str,
    pub gz_bytes: u64,
    pub gz_sha256: &'static str,
    pub max_raw_bytes: u64,
}

/// Single pinned uncompressed artifact in the TinyASR Hugging Face repo.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct RawArtifact {
    pub repo_path: &'static str,
    pub filename: &'static str,
    pub bytes: u64,
    pub sha256: &'static str,
}

/// Curated TinyASR language pack entry.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct TinyAsrPack {
    pub id: &'static str,
    pub display_name: &'static str,
    pub languages: &'static [&'static str],
    pub repo_path: &'static str,
    pub gz_bytes: u64,
    pub gz_sha256: &'static str,
    pub max_raw_bytes: u64,
}

impl TinyAsrPack {
    pub fn raw_filename(&self) -> String {
        format!("{}.tzf", self.id)
    }

    pub fn sha12(&self) -> &str {
        &self.gz_sha256[..12]
    }

    pub fn download_url(&self) -> String {
        hf_resolve_url(self.repo_path)
    }

    pub fn artifact(&self) -> GzArtifact {
        GzArtifact {
            repo_path: self.repo_path,
            raw_filename: "model.tzf",
            gz_bytes: self.gz_bytes,
            gz_sha256: self.gz_sha256,
            max_raw_bytes: self.max_raw_bytes,
        }
    }
}

pub const SILERO_VAD_ARTIFACT: GzArtifact = GzArtifact {
    repo_path: "models/silero_vad.onnx.gz",
    raw_filename: "silero_vad.onnx",
    gz_bytes: 1_936_861,
    gz_sha256: "4f4fd094f7d05a852d037c5c190c91fd2c0b87047f4f788da63ad7322e7fbc13",
    max_raw_bytes: MAX_RAW_VAD_BYTES,
};

pub const TINYLID_ARTIFACT: GzArtifact = GzArtifact {
    repo_path: "models/tinylid.bin.gz",
    raw_filename: "tinylid.bin",
    gz_bytes: 3_877_996,
    gz_sha256: "40237963d6012b31ac8a62a3efe887f0a1a1a07ed6dd99bf0b3e48b739029876",
    max_raw_bytes: MAX_RAW_LID_BYTES,
};

pub const LICENSE_ARTIFACT: RawArtifact = RawArtifact {
    repo_path: "LICENSE",
    filename: "LICENSE",
    bytes: 11_357,
    sha256: "58d1e17ffe5109a7ae296caafcadfdbe6a7d176f0bc4ab01e12a689b0499d8bd",
};

/// Curated set of 13 verified TinyASR packs covering major global languages.
pub const PACK_CATALOG: &[TinyAsrPack] = &[
    TinyAsrPack {
        id: "en-es-it-pt",
        display_name: "TinyASR English / Spanish / Italian / Portuguese",
        languages: &["en", "es", "it", "pt"],
        repo_path: "models/en-es-it-pt.tzf.gz",
        gz_bytes: 32_201_841,
        gz_sha256: "7f2dcfcf16abd076769291aff538afa48ae08697c1ec69b90c7b9896f28b2e20",
        max_raw_bytes: MAX_RAW_PACK_BYTES,
    },
    TinyAsrPack {
        id: "fr-de",
        display_name: "TinyASR French / German",
        languages: &["fr", "de"],
        repo_path: "models/fr-de.tzf.gz",
        gz_bytes: 32_274_593,
        gz_sha256: "bad824503ae2250abab9004e36e863746e540209e01200a2294314e185a6b226",
        max_raw_bytes: MAX_RAW_PACK_BYTES,
    },
    TinyAsrPack {
        id: "zh",
        display_name: "TinyASR Chinese (Simplified / Traditional)",
        languages: &["zh", "zh-Hans", "zh-Hant"],
        repo_path: "models/zh.tzf.gz",
        gz_bytes: 37_248_428,
        gz_sha256: "533cd1ccf30fc6f4e0308dfa81f80f0323bacc51a927c1850a24e7a8e176bb59",
        max_raw_bytes: MAX_RAW_PACK_BYTES,
    },
    TinyAsrPack {
        id: "ja",
        display_name: "TinyASR Japanese",
        languages: &["ja", "ja-Hira", "ja-Kana"],
        repo_path: "models/ja.tzf.gz",
        gz_bytes: 38_764_152,
        gz_sha256: "a45ae9ceefd835f445129186d305162ee40a2c7603b2c8bd762e4a51cbb303d7",
        max_raw_bytes: MAX_RAW_PACK_BYTES,
    },
    TinyAsrPack {
        id: "ko",
        display_name: "TinyASR Korean",
        languages: &["ko"],
        repo_path: "models/ko.tzf.gz",
        gz_bytes: 37_771_646,
        gz_sha256: "90628502ceb88b0d06f7d47a0d01f2a2c5be7ff5df940050c8a58837396a24f0",
        max_raw_bytes: MAX_RAW_PACK_BYTES,
    },
    TinyAsrPack {
        id: "ar",
        display_name: "TinyASR Arabic",
        languages: &[
            "ar",
            "ar-EG",
            "ar-Levantine",
            "ar-Gulf",
            "ar-IQ",
            "ar-MA",
            "ar-DZ",
            "ar-TN",
            "ar-LY",
            "ar-SD",
            "ar-YE",
            "ar-MR",
        ],
        repo_path: "models/ar.tzf.gz",
        gz_bytes: 31_288_180,
        gz_sha256: "ab77dcb6a17fd2b4b0d0ecf1534f6b1147ab28dbabcd6e5a4c4340bdd5eeb4e3",
        max_raw_bytes: MAX_RAW_PACK_BYTES,
    },
    TinyAsrPack {
        id: "hi-mr-ur",
        display_name: "TinyASR Hindi / Marathi / Urdu",
        languages: &["hi", "hi-Deva", "mr", "mr-Deva", "ur"],
        repo_path: "models/hi-mr-ur.tzf.gz",
        gz_bytes: 31_845_582,
        gz_sha256: "e3e961db0dfb0fc7508b70015280a1e7aae97d5a458840ca08b7d475e59a94ed",
        max_raw_bytes: MAX_RAW_PACK_BYTES,
    },
    TinyAsrPack {
        id: "vi",
        display_name: "TinyASR Vietnamese",
        languages: &["vi"],
        repo_path: "models/vi.tzf.gz",
        gz_bytes: 36_794_068,
        gz_sha256: "57435cb0ccc03aabd571b15fe550dcb5474f7abc75d4e7f541aaa7d5cf6d25fe",
        max_raw_bytes: MAX_RAW_PACK_BYTES,
    },
    TinyAsrPack {
        id: "id-ms",
        display_name: "TinyASR Indonesian / Malay",
        languages: &["id", "ms"],
        repo_path: "models/id-ms.tzf.gz",
        gz_bytes: 31_307_736,
        gz_sha256: "5f4dc3a9a59b4ffbac3dfcef3cbd487c1859cb3967f38c1400e7a85230ae7eac",
        max_raw_bytes: MAX_RAW_PACK_BYTES,
    },
    TinyAsrPack {
        id: "tr-az",
        display_name: "TinyASR Turkish / Azerbaijani",
        languages: &["tr", "az"],
        repo_path: "models/tr-az.tzf.gz",
        gz_bytes: 31_313_496,
        gz_sha256: "8c24de3262e4615cb0734a32be7ebf9e48eaddf60d9a9bfd4f95d16bb0691a78",
        max_raw_bytes: MAX_RAW_PACK_BYTES,
    },
    TinyAsrPack {
        id: "nl-sv-no-da-is-af",
        display_name: "TinyASR Dutch / Nordic / Afrikaans",
        languages: &[
            "nl",
            "sv",
            "no",
            "nb",
            "nn",
            "no-Bokmål",
            "no-Nynorsk",
            "da",
            "is",
            "af",
        ],
        repo_path: "models/nl-sv-no-da-is-af.tzf.gz",
        gz_bytes: 38_278_216,
        gz_sha256: "f3953e13b986071c11fc333ae6d9ca973fc0a67e9364fb5203e4ac7082e8d234",
        max_raw_bytes: MAX_RAW_PACK_BYTES,
    },
    TinyAsrPack {
        id: "pl-cs-sk",
        display_name: "TinyASR Polish / Czech / Slovak",
        languages: &["pl", "cs", "sk"],
        repo_path: "models/pl-cs-sk.tzf.gz",
        gz_bytes: 31_813_763,
        gz_sha256: "66ecf9a7b787e9dc77e8b1eb56357e38f309101ea8c531825b34961f8da891fd",
        max_raw_bytes: MAX_RAW_PACK_BYTES,
    },
    TinyAsrPack {
        id: "en-ru-uk",
        display_name: "TinyASR English / Russian / Ukrainian",
        languages: &["en", "ru", "uk"],
        repo_path: "models/en-ru-uk.tzf.gz",
        gz_bytes: 33_400_935,
        gz_sha256: "5215d4e6c90b9c119f1267862d83833ba5b6ea9c28c5df4ebefe4265e26f2f53",
        max_raw_bytes: MAX_RAW_PACK_BYTES,
    },
];

/// Build the pinned Hugging Face resolve URL for a repository-relative path.
pub fn hf_resolve_url(repo_path: &str) -> String {
    format!("https://huggingface.co/{TINYASR_HF_REPO}/resolve/{TINYASR_HF_REV}/{repo_path}")
}

/// Look up a curated pack by ID.
pub fn find_pack(id: &str) -> Option<&'static TinyAsrPack> {
    let trimmed = id.trim();
    PACK_CATALOG
        .iter()
        .find(|p| p.id.eq_ignore_ascii_case(trimmed))
}

/// Look up the configured pack from `config.transcription.tinyasr_pack`.
pub fn configured_pack(config: &Config) -> Option<&'static TinyAsrPack> {
    find_pack(&config.transcription.tinyasr_pack)
}

/// Return whether `pack` supports `language` (`None`, `""`, or `"auto"` always fits).
pub fn pack_fits_language(pack: &TinyAsrPack, language: Option<&str>) -> bool {
    let Some(raw) = language.map(str::trim) else {
        return true;
    };
    if raw.is_empty() || raw.eq_ignore_ascii_case("auto") {
        return true;
    }
    let norm = raw.replace('_', "-").to_ascii_lowercase();
    let base = norm.split('-').next().unwrap_or(&norm);
    pack.languages.iter().any(|code| {
        let code_norm = code.replace('_', "-").to_ascii_lowercase();
        let code_base = code_norm.split('-').next().unwrap_or(&code_norm);
        code_norm == norm || code_base == base
    })
}

/// Recommend the best curated pack for an explicit language tag.
pub fn recommended_pack_for_language(language: Option<&str>) -> &'static TinyAsrPack {
    let Some(raw) = language.map(str::trim) else {
        return &PACK_CATALOG[0];
    };
    if raw.is_empty() || raw.eq_ignore_ascii_case("auto") {
        return &PACK_CATALOG[0];
    }
    PACK_CATALOG
        .iter()
        .find(|p| pack_fits_language(p, Some(raw)))
        .unwrap_or(&PACK_CATALOG[0])
}

/// Root storage directory for TinyASR artifacts.
pub fn tinyasr_root_dir(config: &Config) -> PathBuf {
    config.transcription.model_path.join("tinyasr")
}

/// Content-addressed directory for a specific TinyASR pack generation.
pub fn pack_generation_dir(config: &Config, pack: &TinyAsrPack) -> PathBuf {
    tinyasr_root_dir(config)
        .join("packs")
        .join(pack.id)
        .join(pack.sha12())
}

/// Path to the decompressed `.tzf` pack weights file.
pub fn pack_weights_path(config: &Config, pack: &TinyAsrPack) -> PathBuf {
    pack_generation_dir(config, pack).join(pack.raw_filename())
}

/// Content-addressed directory for shared Silero VAD + TinyLID artifacts.
pub fn shared_generation_dir(config: &Config) -> PathBuf {
    tinyasr_root_dir(config)
        .join("shared")
        .join(&SILERO_VAD_ARTIFACT.gz_sha256[..12])
}

/// Path to the decompressed `silero_vad.onnx` file used by TinyASR.
pub fn shared_vad_path(config: &Config) -> PathBuf {
    shared_generation_dir(config).join(SILERO_VAD_ARTIFACT.raw_filename)
}

/// Path to the decompressed `tinylid.bin` file used by TinyASR.
pub fn shared_lid_path(config: &Config) -> PathBuf {
    shared_generation_dir(config).join(TINYLID_ARTIFACT.raw_filename)
}

/// Fast non-hashing check for whether a pack and shared VAD/LID files are
/// completely installed (marker + non-empty files present).
pub fn pack_installed_fast(config: &Config, pack: &TinyAsrPack) -> bool {
    let pack_dir = pack_generation_dir(config, pack);
    let shared_dir = shared_generation_dir(config);
    file_non_empty(&pack_dir.join(pack.raw_filename()))
        && file_non_empty(&pack_dir.join(LICENSE_ARTIFACT.filename))
        && pack_dir.join(MODEL_COMPLETE_MARKER).is_file()
        && file_non_empty(&shared_dir.join(SILERO_VAD_ARTIFACT.raw_filename))
        && file_non_empty(&shared_dir.join(TINYLID_ARTIFACT.raw_filename))
        && file_non_empty(&shared_dir.join(LICENSE_ARTIFACT.filename))
        && shared_dir.join(MODEL_COMPLETE_MARKER).is_file()
}

fn file_non_empty(path: &Path) -> bool {
    std::fs::metadata(path)
        .map(|m| m.is_file() && m.len() > 0)
        .unwrap_or(false)
}

/// Resolved paths returned after installing a TinyASR pack and shared assets.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct InstalledPackPaths {
    pub model_path: PathBuf,
    pub vad_path: PathBuf,
    pub lid_path: PathBuf,
}

/// Install a curated pack plus shared Silero VAD, TinyLID, and Apache-2.0 LICENSE
/// into content-addressed directories under `config.transcription.model_path`.
pub fn install_pack(config: &Config, pack: &TinyAsrPack) -> Result<InstalledPackPaths, String> {
    let root = tinyasr_root_dir(config);
    std::fs::create_dir_all(&root)
        .map_err(|e| format!("failed to create {}: {e}", root.display()))?;
    let lock_path = root.join(".install.lock");
    let lock_file = File::options()
        .create(true)
        .read(true)
        .write(true)
        .truncate(false)
        .open(&lock_path)
        .map_err(|e| format!("failed to open {}: {e}", lock_path.display()))?;
    lock_file
        .lock_exclusive()
        .map_err(|e| format!("failed to acquire lock {}: {e}", lock_path.display()))?;

    let result = install_pack_locked(config, pack);
    let _ = lock_file.unlock();
    result
}

fn install_pack_locked(config: &Config, pack: &TinyAsrPack) -> Result<InstalledPackPaths, String> {
    let shared_dir = shared_generation_dir(config);
    let vad_path = shared_dir.join(SILERO_VAD_ARTIFACT.raw_filename);
    let lid_path = shared_dir.join(TINYLID_ARTIFACT.raw_filename);
    let shared_lic = shared_dir.join(LICENSE_ARTIFACT.filename);
    let shared_marker = shared_dir.join(MODEL_COMPLETE_MARKER);

    if !(file_non_empty(&vad_path)
        && file_non_empty(&lid_path)
        && file_non_empty(&shared_lic)
        && shared_marker.is_file())
    {
        std::fs::create_dir_all(&shared_dir)
            .map_err(|e| format!("failed to create {}: {e}", shared_dir.display()))?;
        if !file_non_empty(&vad_path) {
            download_and_install_gz(&SILERO_VAD_ARTIFACT, &vad_path)?;
        }
        if !file_non_empty(&lid_path) {
            download_and_install_gz(&TINYLID_ARTIFACT, &lid_path)?;
        }
        if !file_non_empty(&shared_lic) {
            download_and_install_raw(&LICENSE_ARTIFACT, &shared_lic)?;
        }
        write_marker(&shared_marker, SILERO_VAD_ARTIFACT.gz_sha256)?;
    }

    let pack_dir = pack_generation_dir(config, pack);
    let model_path = pack_dir.join(pack.raw_filename());
    let pack_lic = pack_dir.join(LICENSE_ARTIFACT.filename);
    let pack_marker = pack_dir.join(MODEL_COMPLETE_MARKER);

    if !(file_non_empty(&model_path) && file_non_empty(&pack_lic) && pack_marker.is_file()) {
        std::fs::create_dir_all(&pack_dir)
            .map_err(|e| format!("failed to create {}: {e}", pack_dir.display()))?;
        if !file_non_empty(&model_path) {
            let gz_spec = GzArtifact {
                repo_path: pack.repo_path,
                raw_filename: "model.tzf",
                gz_bytes: pack.gz_bytes,
                gz_sha256: pack.gz_sha256,
                max_raw_bytes: pack.max_raw_bytes,
            };
            download_and_install_gz(&gz_spec, &model_path)?;
        }
        if !file_non_empty(&pack_lic) {
            // Reuse already-verified shared LICENSE when present.
            if file_non_empty(&shared_lic) {
                std::fs::copy(&shared_lic, &pack_lic)
                    .map_err(|e| format!("failed to copy LICENSE: {e}"))?;
            } else {
                download_and_install_raw(&LICENSE_ARTIFACT, &pack_lic)?;
            }
        }
        write_marker(&pack_marker, pack.gz_sha256)?;
    }

    Ok(InstalledPackPaths {
        model_path,
        vad_path,
        lid_path,
    })
}

fn http_agent() -> ureq::Agent {
    let config = ureq::Agent::config_builder()
        .timeout_global(Some(Duration::from_secs(300)))
        .build();
    config.into()
}

fn download_and_install_gz(spec: &GzArtifact, dest: &Path) -> Result<(), String> {
    let url = hf_resolve_url(spec.repo_path);
    let agent = http_agent();
    let response = agent
        .get(&url)
        .header("User-Agent", "minutes-tinyasr-installer/1.0")
        .call()
        .map_err(|e| format!("failed to download {url}: {e}"))?;
    let mut reader = response.into_body().into_reader();
    install_gz_artifact_from_reader(
        &mut reader,
        dest,
        spec.gz_bytes,
        spec.gz_sha256,
        spec.max_raw_bytes,
    )
}

fn download_and_install_raw(spec: &RawArtifact, dest: &Path) -> Result<(), String> {
    let url = hf_resolve_url(spec.repo_path);
    let agent = http_agent();
    let response = agent
        .get(&url)
        .header("User-Agent", "minutes-tinyasr-installer/1.0")
        .call()
        .map_err(|e| format!("failed to download {url}: {e}"))?;
    let mut reader = response.into_body().into_reader();
    install_raw_artifact_from_reader(&mut reader, dest, spec.bytes, spec.sha256)
}

/// Stream a gzipped artifact from `reader`, enforce exact byte count and SHA-256
/// before decompressing with a hard `max_raw_bytes` ceiling, and atomically rename
/// the decompressed output into `dest`. Temporary sibling files are always deleted
/// on error.
pub fn install_gz_artifact_from_reader(
    reader: &mut impl Read,
    dest: &Path,
    expected_gz_bytes: u64,
    expected_gz_sha256: &str,
    max_raw_bytes: u64,
) -> Result<(), String> {
    let parent = dest
        .parent()
        .ok_or_else(|| format!("destination has no parent directory: {}", dest.display()))?;
    std::fs::create_dir_all(parent)
        .map_err(|e| format!("failed to create {}: {e}", parent.display()))?;

    let gz_tmp = temp_sibling_path(dest, "gz.part");
    let raw_tmp = temp_sibling_path(dest, "part");

    let res = (|| -> Result<(), String> {
        let mut gz_file = File::create(&gz_tmp)
            .map_err(|e| format!("failed to create {}: {e}", gz_tmp.display()))?;
        let mut hasher = Sha256::new();
        let mut total = 0u64;
        let mut buf = [0u8; 64 * 1024];
        loop {
            let n = reader
                .read(&mut buf)
                .map_err(|e| format!("failed reading compressed stream: {e}"))?;
            if n == 0 {
                break;
            }
            total = total.saturating_add(n as u64);
            if total > expected_gz_bytes {
                return Err(format!(
                    "compressed artifact exceeded expected size ({total} > {expected_gz_bytes} bytes)"
                ));
            }
            hasher.update(&buf[..n]);
            gz_file
                .write_all(&buf[..n])
                .map_err(|e| format!("failed writing {}: {e}", gz_tmp.display()))?;
        }
        gz_file
            .flush()
            .map_err(|e| format!("failed flushing {}: {e}", gz_tmp.display()))?;
        drop(gz_file);

        if total != expected_gz_bytes {
            return Err(format!(
                "compressed artifact size mismatch (got {total}, expected {expected_gz_bytes})"
            ));
        }
        let actual_sha = hex_lower(&hasher.finalize());
        if !actual_sha.eq_ignore_ascii_case(expected_gz_sha256) {
            return Err(format!(
                "compressed artifact SHA-256 mismatch (got {actual_sha}, expected {expected_gz_sha256})"
            ));
        }

        // Decompress strictly after digest verification, with a hard ceiling.
        let gz_read = File::open(&gz_tmp)
            .map_err(|e| format!("failed reopening {}: {e}", gz_tmp.display()))?;
        let mut decoder = flate2::read::GzDecoder::new(gz_read);
        let mut raw_file = File::create(&raw_tmp)
            .map_err(|e| format!("failed creating {}: {e}", raw_tmp.display()))?;
        let mut raw_total = 0u64;
        loop {
            let n = decoder
                .read(&mut buf)
                .map_err(|e| format!("failed decompressing gzip artifact: {e}"))?;
            if n == 0 {
                break;
            }
            raw_total = raw_total.saturating_add(n as u64);
            if raw_total > max_raw_bytes {
                return Err(format!(
                    "decompressed artifact exceeded safety ceiling ({raw_total} > {max_raw_bytes} bytes)"
                ));
            }
            raw_file
                .write_all(&buf[..n])
                .map_err(|e| format!("failed writing {}: {e}", raw_tmp.display()))?;
        }
        if raw_total == 0 {
            return Err("decompressed artifact was empty".to_string());
        }
        raw_file
            .sync_all()
            .map_err(|e| format!("failed syncing {}: {e}", raw_tmp.display()))?;
        drop(raw_file);

        std::fs::rename(&raw_tmp, dest).map_err(|e| {
            format!(
                "failed renaming {} to {}: {e}",
                raw_tmp.display(),
                dest.display()
            )
        })?;
        Ok(())
    })();

    let _ = std::fs::remove_file(&gz_tmp);
    if res.is_err() {
        let _ = std::fs::remove_file(&raw_tmp);
    }
    res
}

/// Stream a raw artifact from `reader`, verify exact byte count and SHA-256,
/// sync, and atomically rename into `dest`.
pub fn install_raw_artifact_from_reader(
    reader: &mut impl Read,
    dest: &Path,
    expected_bytes: u64,
    expected_sha256: &str,
) -> Result<(), String> {
    let parent = dest
        .parent()
        .ok_or_else(|| format!("destination has no parent directory: {}", dest.display()))?;
    std::fs::create_dir_all(parent)
        .map_err(|e| format!("failed to create {}: {e}", parent.display()))?;
    let tmp = temp_sibling_path(dest, "part");

    let res = (|| -> Result<(), String> {
        let mut f =
            File::create(&tmp).map_err(|e| format!("failed creating {}: {e}", tmp.display()))?;
        let mut hasher = Sha256::new();
        let mut total = 0u64;
        let mut buf = [0u8; 16 * 1024];
        loop {
            let n = reader
                .read(&mut buf)
                .map_err(|e| format!("failed reading artifact stream: {e}"))?;
            if n == 0 {
                break;
            }
            total = total.saturating_add(n as u64);
            if total > expected_bytes {
                return Err(format!(
                    "artifact exceeded expected size ({total} > {expected_bytes} bytes)"
                ));
            }
            hasher.update(&buf[..n]);
            f.write_all(&buf[..n])
                .map_err(|e| format!("failed writing {}: {e}", tmp.display()))?;
        }
        if total != expected_bytes {
            return Err(format!(
                "artifact size mismatch (got {total}, expected {expected_bytes})"
            ));
        }
        let actual_sha = hex_lower(&hasher.finalize());
        if !actual_sha.eq_ignore_ascii_case(expected_sha256) {
            return Err(format!(
                "artifact SHA-256 mismatch (got {actual_sha}, expected {expected_sha256})"
            ));
        }
        f.sync_all()
            .map_err(|e| format!("failed syncing {}: {e}", tmp.display()))?;
        drop(f);
        std::fs::rename(&tmp, dest).map_err(|e| {
            format!(
                "failed renaming {} to {}: {e}",
                tmp.display(),
                dest.display()
            )
        })?;
        Ok(())
    })();

    if res.is_err() {
        let _ = std::fs::remove_file(&tmp);
    }
    res
}

fn write_marker(marker_path: &Path, sha256: &str) -> Result<(), String> {
    let tmp = temp_sibling_path(marker_path, "part");
    let res = (|| -> Result<(), String> {
        let mut f =
            File::create(&tmp).map_err(|e| format!("failed creating {}: {e}", tmp.display()))?;
        writeln!(f, "{sha256}").map_err(|e| format!("failed writing {}: {e}", tmp.display()))?;
        f.sync_all()
            .map_err(|e| format!("failed syncing {}: {e}", tmp.display()))?;
        drop(f);
        std::fs::rename(&tmp, marker_path)
            .map_err(|e| format!("failed finalizing {}: {e}", marker_path.display()))?;
        Ok(())
    })();
    if res.is_err() {
        let _ = std::fs::remove_file(&tmp);
    }
    res
}

fn temp_sibling_path(dest: &Path, ext: &str) -> PathBuf {
    let name = dest
        .file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .unwrap_or_else(|| "artifact".to_string());
    let nonce = std::process::id();
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_nanos())
        .unwrap_or(0);
    dest.with_file_name(format!(".{name}.{nonce}.{nanos}.{ext}"))
}

fn hex_lower(bytes: &[u8]) -> String {
    let mut out = String::with_capacity(bytes.len() * 2);
    for b in bytes {
        use std::fmt::Write;
        let _ = write!(&mut out, "{b:02x}");
    }
    out
}

/// Platform filename for the supervised TinyASR worker binary.
pub fn worker_file_name() -> &'static str {
    if cfg!(windows) {
        "minutes-tinyasr-worker.exe"
    } else {
        WORKER_BIN_BASENAME
    }
}

/// Locate a trusted `minutes-tinyasr-worker` executable without spawning it.
///
/// Search order:
/// 1. Explicit `MINUTES_TINYASR_WORKER` environment variable override
/// 2. Sibling executable next to `std::env::current_exe()`
/// 3. `~/.minutes/bin/minutes-tinyasr-worker`
pub fn resolve_worker_binary() -> Option<PathBuf> {
    let mut candidates = Vec::new();
    if let Some(env_path) = std::env::var_os(WORKER_BIN_ENV).filter(|s| !s.is_empty()) {
        candidates.push(PathBuf::from(env_path));
    }
    for dir in crate::engine_process::exe_candidate_dirs() {
        candidates.push(dir.join(worker_file_name()));
    }
    if let Some(home) = dirs::home_dir() {
        candidates.push(home.join(".minutes").join("bin").join(worker_file_name()));
    }

    candidates
        .into_iter()
        .find(|candidate| is_trusted_executable(candidate))
}

/// Whether a trusted `minutes-tinyasr-worker` executable is present on disk.
pub fn worker_available() -> bool {
    resolve_worker_binary().is_some()
}

fn is_trusted_executable(path: &Path) -> bool {
    let Ok(meta) = std::fs::metadata(path) else {
        return false;
    };
    if !meta.is_file() {
        return false;
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let mode = meta.permissions().mode();
        if mode & 0o111 == 0 {
            return false;
        }
        // Reject world-writable binary or parent directory.
        if mode & 0o002 != 0 {
            return false;
        }
        if let Some(parent) = path.parent() {
            if let Ok(pmeta) = std::fs::metadata(parent) {
                if pmeta.permissions().mode() & 0o002 != 0 {
                    return false;
                }
            }
        }
    }
    true
}

/// Single recognized word returned by TinyASR.
#[derive(Debug, Clone, PartialEq, serde::Serialize, serde::Deserialize)]
pub struct TinyAsrWord {
    pub text: String,
    pub start: f32,
    pub end: f32,
    #[serde(default)]
    pub join: bool,
}

/// Grouped transcript segment built from TinyASR word outputs.
#[derive(Debug, Clone, PartialEq)]
pub struct TinyAsrSegment {
    pub start_secs: f64,
    pub end_secs: f64,
    pub text: String,
    pub words: Vec<TinyAsrWord>,
}

const SEGMENT_PAUSE_SECS: f64 = 1.2;
const SEGMENT_MAX_DURATION_SECS: f64 = 15.0;
const SEGMENT_MAX_WORDS: usize = 28;

/// Group word-level TinyASR output into readable transcript segments.
///
/// Honors `word.join` so CJK characters, Khmer syllables, and attached
/// punctuation are concatenated without spurious spaces.
pub fn group_words_into_segments(words: &[TinyAsrWord]) -> Vec<TinyAsrSegment> {
    let mut segments = Vec::new();
    let mut cur_words: Vec<TinyAsrWord> = Vec::new();
    let mut cur_text = String::new();
    let mut cur_start = 0.0f64;
    let mut cur_end = 0.0f64;

    let flush = |segments: &mut Vec<TinyAsrSegment>,
                 cur_words: &mut Vec<TinyAsrWord>,
                 cur_text: &mut String,
                 cur_start: f64,
                 cur_end: f64| {
        let trimmed = cur_text.trim();
        if !trimmed.is_empty() && !cur_words.is_empty() {
            segments.push(TinyAsrSegment {
                start_secs: cur_start,
                end_secs: cur_end.max(cur_start),
                text: trimmed.to_string(),
                words: std::mem::take(cur_words),
            });
        } else {
            cur_words.clear();
        }
        cur_text.clear();
    };

    for word in words {
        if word.text.is_empty() {
            continue;
        }
        let w_start = (word.start as f64).max(0.0);
        let w_end = (word.end as f64).max(w_start);

        if !cur_words.is_empty() {
            let pause = w_start - cur_end;
            let duration = w_end - cur_start;
            if pause >= SEGMENT_PAUSE_SECS
                || duration >= SEGMENT_MAX_DURATION_SECS
                || cur_words.len() >= SEGMENT_MAX_WORDS
            {
                flush(
                    &mut segments,
                    &mut cur_words,
                    &mut cur_text,
                    cur_start,
                    cur_end,
                );
            }
        }

        if cur_words.is_empty() {
            cur_start = w_start;
        } else if !word.join {
            cur_text.push(' ');
        }
        cur_text.push_str(&word.text);
        cur_end = w_end;
        cur_words.push(word.clone());

        if ends_sentence(&word.text) {
            flush(
                &mut segments,
                &mut cur_words,
                &mut cur_text,
                cur_start,
                cur_end,
            );
        }
    }

    flush(
        &mut segments,
        &mut cur_words,
        &mut cur_text,
        cur_start,
        cur_end,
    );
    segments
}

fn ends_sentence(text: &str) -> bool {
    let trimmed = text.trim_end();
    trimmed.ends_with(['.', '!', '?', '。', '！', '？'])
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::HashSet;
    use std::io::Cursor;

    #[test]
    fn catalog_ids_are_unique_and_digests_are_valid_sha256() {
        let mut ids = HashSet::new();
        for pack in PACK_CATALOG {
            assert!(ids.insert(pack.id), "duplicate pack id: {}", pack.id);
            assert_eq!(pack.gz_sha256.len(), 64, "bad sha256 len for {}", pack.id);
            assert!(
                pack.gz_sha256.bytes().all(|b| b.is_ascii_hexdigit()),
                "non-hex sha256 for {}",
                pack.id
            );
            assert!(pack.gz_bytes > 10_000_000, "unexpectedly small {}", pack.id);
            assert!(
                !pack.languages.is_empty(),
                "empty languages for {}",
                pack.id
            );
        }
        assert!(find_pack(DEFAULT_TINYASR_PACK_ID).is_some());
        assert_eq!(SILERO_VAD_ARTIFACT.gz_sha256.len(), 64);
        assert_eq!(TINYLID_ARTIFACT.gz_sha256.len(), 64);
        assert_eq!(LICENSE_ARTIFACT.sha256.len(), 64);
    }

    #[test]
    fn language_matching_and_recommendation() {
        let en = find_pack("en-es-it-pt").unwrap();
        assert!(pack_fits_language(en, None));
        assert!(pack_fits_language(en, Some("")));
        assert!(pack_fits_language(en, Some("auto")));
        assert!(pack_fits_language(en, Some("en")));
        assert!(pack_fits_language(en, Some("en-US")));
        assert!(pack_fits_language(en, Some("pt_BR")));
        assert!(!pack_fits_language(en, Some("ja")));

        let zh = find_pack("zh").unwrap();
        assert!(pack_fits_language(zh, Some("zh")));
        assert!(pack_fits_language(zh, Some("zh-Hans")));
        assert!(pack_fits_language(zh, Some("zh_TW")));
        assert!(!pack_fits_language(zh, Some("en")));

        let nordic = find_pack("nl-sv-no-da-is-af").unwrap();
        assert!(pack_fits_language(nordic, Some("no")));
        assert!(pack_fits_language(nordic, Some("no-Bokmål")));

        assert_eq!(recommended_pack_for_language(Some("ja")).id, "ja");
        assert_eq!(recommended_pack_for_language(Some("ar-EG")).id, "ar");
        assert_eq!(
            recommended_pack_for_language(Some("auto")).id,
            DEFAULT_TINYASR_PACK_ID
        );
    }

    #[test]
    fn group_words_honors_join_punctuation_and_pauses() {
        let words = vec![
            TinyAsrWord {
                text: "Hello".into(),
                start: 0.0,
                end: 0.4,
                join: false,
            },
            TinyAsrWord {
                text: "world.".into(),
                start: 0.45,
                end: 0.9,
                join: false,
            },
            TinyAsrWord {
                text: "你".into(),
                start: 1.5,
                end: 1.7,
                join: false,
            },
            TinyAsrWord {
                text: "好".into(),
                start: 1.7,
                end: 1.9,
                join: true,
            },
            TinyAsrWord {
                text: "。".into(),
                start: 1.9,
                end: 2.0,
                join: true,
            },
            TinyAsrWord {
                text: "Later".into(),
                start: 4.0,
                end: 4.3,
                join: false,
            },
            TinyAsrWord {
                text: "now".into(),
                start: 6.0,
                end: 6.3,
                join: false,
            },
        ];

        let segs = group_words_into_segments(&words);
        assert_eq!(segs.len(), 4);
        assert_eq!(segs[0].text, "Hello world.");
        assert_eq!(segs[1].text, "你好。");
        assert_eq!(segs[2].text, "Later");
        assert_eq!(segs[3].text, "now");
    }

    fn gzip_bytes(input: &[u8]) -> (Vec<u8>, String) {
        use flate2::write::GzEncoder;
        use flate2::Compression;
        let mut encoder = GzEncoder::new(Vec::new(), Compression::default());
        encoder.write_all(input).unwrap();
        let gz = encoder.finish().unwrap();
        let sha = hex_lower(&Sha256::digest(&gz));
        (gz, sha)
    }

    #[test]
    fn gz_installer_verifies_sha256_and_rejects_tamper_or_bomb() {
        let dir = tempfile::tempdir().unwrap();
        let payload = b"tinyasr test model weights payload";
        let (gz, sha) = gzip_bytes(payload);

        // Happy path
        let dest = dir.path().join("model.tzf");
        install_gz_artifact_from_reader(&mut Cursor::new(&gz), &dest, gz.len() as u64, &sha, 1024)
            .unwrap();
        assert_eq!(std::fs::read(&dest).unwrap(), payload);

        // Tampered SHA-256 rejected and dest not created
        let bad_dest = dir.path().join("bad.tzf");
        let err = install_gz_artifact_from_reader(
            &mut Cursor::new(&gz),
            &bad_dest,
            gz.len() as u64,
            "0000000000000000000000000000000000000000000000000000000000000000",
            1024,
        )
        .unwrap_err();
        assert!(err.contains("SHA-256 mismatch"), "unexpected err: {err}");
        assert!(!bad_dest.exists());

        // Decompression ceiling enforced
        let bomb_dest = dir.path().join("bomb.tzf");
        let err = install_gz_artifact_from_reader(
            &mut Cursor::new(&gz),
            &bomb_dest,
            gz.len() as u64,
            &sha,
            8,
        )
        .unwrap_err();
        assert!(err.contains("safety ceiling"), "unexpected err: {err}");
        assert!(!bomb_dest.exists());
    }
}
