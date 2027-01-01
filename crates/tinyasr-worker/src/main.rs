//! Pure-Rust supervised JSON-lines worker for `engine = "tinyasr"` (RFC 0012).
//!
//! Runs in a separate child process so panics, crashes, or corrupt model files
//! can never affect recording or WAV preservation (RFC 0004 failure isolation).
//! Keeping `tinyasr` in this excluded crate also preserves `crates.io`
//! publishability of `minutes-core` and `minutes-cli` (no `git =` deps there).

#![forbid(unsafe_code)]

use std::io::{self, BufRead, Write};
use std::path::Path;
use std::time::Instant;

use serde::{Deserialize, Serialize};
use tinyasr::{Models, Transcription, Word};

const TINYASR_REV: &str = "c2e03f26442a";
const CHUNK_SAMPLES: usize = 16_000;
const MAX_HOTWORDS: usize = 64;
const MAX_HOTWORD_CHARS: usize = 64;

#[derive(Debug, Deserialize)]
struct TranscribeRequest {
    wav_path: String,
    model_path: String,
    vad_path: String,
    #[serde(default)]
    lid_path: Option<String>,
    #[serde(default)]
    pack_languages: Vec<String>,
    #[serde(default)]
    language: Option<String>,
    #[serde(default)]
    hotwords: Vec<String>,
    #[serde(default)]
    threads: Option<usize>,
}

#[derive(Debug, Deserialize)]
#[serde(tag = "op", rename_all = "snake_case")]
enum Request {
    Health,
    Transcribe(TranscribeRequest),
    Shutdown,
}

#[derive(Debug, Serialize)]
struct WordOut {
    text: String,
    start: f32,
    end: f32,
    join: bool,
}

#[derive(Debug, Serialize)]
#[serde(untagged)]
enum Response {
    Health {
        ok: bool,
        worker_version: &'static str,
        tinyasr_rev: &'static str,
    },
    Transcribe {
        ok: bool,
        words: Vec<WordOut>,
        #[serde(skip_serializing_if = "Option::is_none")]
        detected_language: Option<String>,
        no_speech_by_lid: bool,
        load_ms: f64,
        transcribe_ms: f64,
    },
    Ack {
        ok: bool,
    },
    Error {
        ok: bool,
        error: String,
    },
}

struct CachedModels {
    model_path: String,
    vad_path: String,
    models: Models,
    threads: usize,
}

struct CachedLid {
    lid_path: String,
    vad_path: String,
    model: tinyasr::lid::Model,
}

#[derive(Default)]
struct WorkerState {
    cached_models: Option<CachedModels>,
    cached_lid: Option<CachedLid>,
}

fn read_wav_f32_16k(path: &Path) -> Result<Vec<f32>, String> {
    let mut reader = hound::WavReader::open(path)
        .map_err(|e| format!("failed to open wav {}: {e}", path.display()))?;
    let spec = reader.spec();
    if spec.sample_rate != 16_000 {
        return Err(format!(
            "expected 16000 Hz wav, got {} Hz",
            spec.sample_rate
        ));
    }
    if spec.channels != 1 {
        return Err(format!(
            "expected mono wav (1 channel), got {} channels",
            spec.channels
        ));
    }

    let samples: Vec<f32> = match spec.sample_format {
        hound::SampleFormat::Float => {
            if spec.bits_per_sample != 32 {
                return Err(format!(
                    "unsupported float wav bit depth: {}",
                    spec.bits_per_sample
                ));
            }
            reader
                .samples::<f32>()
                .collect::<Result<Vec<f32>, _>>()
                .map_err(|e| format!("failed reading float wav samples: {e}"))?
        }
        hound::SampleFormat::Int => {
            if spec.bits_per_sample == 0 || spec.bits_per_sample > 32 {
                return Err(format!(
                    "unsupported int wav bit depth: {}",
                    spec.bits_per_sample
                ));
            }
            let scale = (1_i64 << (spec.bits_per_sample - 1)) as f32;
            reader
                .samples::<i32>()
                .map(|res| res.map(|s| s as f32 / scale))
                .collect::<Result<Vec<f32>, _>>()
                .map_err(|e| format!("failed reading int wav samples: {e}"))?
        }
    };

    if samples.is_empty() {
        return Err("wav contains no audio samples".to_string());
    }
    Ok(samples)
}

fn normalize_tag(s: &str) -> String {
    s.trim().replace('_', "-").to_ascii_lowercase()
}

fn match_pack_language(requested: &str, model_langs: &[&str]) -> Option<String> {
    let req_norm = normalize_tag(requested);
    if req_norm.is_empty() {
        return None;
    }
    if let Some(exact) = model_langs
        .iter()
        .find(|code| normalize_tag(code) == req_norm)
    {
        return Some((*exact).to_string());
    }
    let req_base = req_norm.split('-').next().unwrap_or(&req_norm);
    if let Some(base_match) = model_langs.iter().find(|code| {
        let code_norm = normalize_tag(code);
        code_norm.split('-').next().unwrap_or(&code_norm) == req_base
    }) {
        return Some((*base_match).to_string());
    }
    None
}

fn sanitize_hotwords(raw: &[String]) -> Vec<String> {
    let mut out = Vec::new();
    for phrase in raw {
        let trimmed = phrase.trim();
        if trimmed.is_empty() || trimmed.chars().count() > MAX_HOTWORD_CHARS {
            continue;
        }
        if out
            .iter()
            .any(|existing: &String| existing.eq_ignore_ascii_case(trimmed))
        {
            continue;
        }
        out.push(trimmed.to_string());
        if out.len() >= MAX_HOTWORDS {
            break;
        }
    }
    out
}

fn round_ms(ms: f64) -> f64 {
    (ms * 100.0).round() / 100.0
}

fn handle_transcribe(state: &mut WorkerState, req: &TranscribeRequest) -> Response {
    let wav_path = req.wav_path.as_str();
    let model_path = req.model_path.as_str();
    let vad_path = req.vad_path.as_str();
    let lid_path = req.lid_path.as_deref();
    let pack_languages = req.pack_languages.as_slice();
    let language = req.language.as_deref();
    let hotwords = req.hotwords.as_slice();
    let threads = req.threads;
    let t_load = Instant::now();
    let desired_threads = threads.unwrap_or(4).clamp(1, 16);

    let need_reload = state
        .cached_models
        .as_ref()
        .is_none_or(|c| c.model_path != model_path || c.vad_path != vad_path);
    if need_reload {
        let mut models = match Models::load_file(Path::new(model_path), Path::new(vad_path)) {
            Ok(m) => m,
            Err(e) => {
                return Response::Error {
                    ok: false,
                    error: format!("failed to load TinyASR model: {e}"),
                };
            }
        };
        models.set_threads(desired_threads);
        state.cached_models = Some(CachedModels {
            model_path: model_path.to_string(),
            vad_path: vad_path.to_string(),
            models,
            threads: desired_threads,
        });
    } else if let Some(cached) = state.cached_models.as_mut() {
        if cached.threads != desired_threads {
            cached.models.set_threads(desired_threads);
            cached.threads = desired_threads;
        }
    }

    if let Some(lid_p) = lid_path.filter(|s| !s.trim().is_empty()) {
        let need_lid = state
            .cached_lid
            .as_ref()
            .is_none_or(|c| c.lid_path != lid_p || c.vad_path != vad_path);
        if need_lid {
            let vad_bytes = match std::fs::read(vad_path) {
                Ok(b) => b,
                Err(e) => {
                    return Response::Error {
                        ok: false,
                        error: format!("failed to read silero vad for tinylid: {e}"),
                    };
                }
            };
            let mut lid = match tinyasr::lid::Model::from_file(Path::new(lid_p)) {
                Ok(m) => m,
                Err(e) => {
                    return Response::Error {
                        ok: false,
                        error: format!("failed to load tinylid model: {e}"),
                    };
                }
            };
            if let Err(e) = lid.set_vad(&vad_bytes) {
                return Response::Error {
                    ok: false,
                    error: format!("failed to attach silero vad to tinylid: {e}"),
                };
            }
            state.cached_lid = Some(CachedLid {
                lid_path: lid_p.to_string(),
                vad_path: vad_path.to_string(),
                model: lid,
            });
        }
    }
    let load_ms = t_load.elapsed().as_secs_f64() * 1000.0;

    let samples = match read_wav_f32_16k(Path::new(wav_path)) {
        Ok(s) => s,
        Err(error) => return Response::Error { ok: false, error },
    };

    let cached_models = state.cached_models.as_ref().expect("models loaded");
    let model_langs_owned: Vec<String> = cached_models
        .models
        .langs()
        .iter()
        .map(|s| (*s).to_string())
        .collect();
    let model_langs: Vec<&str> = model_langs_owned.iter().map(String::as_str).collect();

    let t_tr = Instant::now();
    let explicit_lang = language
        .map(str::trim)
        .filter(|l| !l.is_empty() && !l.eq_ignore_ascii_case("auto"));

    let selected_lang: String;
    let detected_language: Option<String>;

    if let Some(req_lang) = explicit_lang {
        match match_pack_language(req_lang, &model_langs) {
            Some(matched) => {
                selected_lang = matched.clone();
                detected_language = Some(matched);
            }
            None => {
                return Response::Error {
                    ok: false,
                    error: format!(
                        "requested language '{}' is not supported by loaded pack languages [{}]",
                        req_lang,
                        model_langs.join(", ")
                    ),
                };
            }
        }
    } else if let Some(cached_lid) = state.cached_lid.as_mut() {
        let lid_candidates: Vec<&str> = if !model_langs.is_empty() {
            model_langs.clone()
        } else {
            pack_languages.iter().map(String::as_str).collect()
        };
        if lid_candidates.is_empty() {
            selected_lang = "en".to_string();
            detected_language = None;
        } else {
            match cached_lid.model.detect(&samples, &lid_candidates) {
                None => {
                    let transcribe_ms = t_tr.elapsed().as_secs_f64() * 1000.0;
                    return Response::Transcribe {
                        ok: true,
                        words: Vec::new(),
                        detected_language: None,
                        no_speech_by_lid: true,
                        load_ms: round_ms(load_ms),
                        transcribe_ms: round_ms(transcribe_ms),
                    };
                }
                Some((lang, _prob)) => {
                    let resolved = match_pack_language(&lang, &model_langs).unwrap_or(lang);
                    detected_language = Some(resolved.clone());
                    selected_lang = resolved;
                }
            }
        }
    } else {
        selected_lang = pack_languages
            .iter()
            .find_map(|l| match_pack_language(l, &model_langs))
            .or_else(|| model_langs.first().map(|s| (*s).to_string()))
            .unwrap_or_else(|| "en".to_string());
        detected_language = Some(selected_lang.clone());
    }

    let mut tr =
        match Transcription::new(&cached_models.models, &selected_lang, tinyasr::DEFAULT_BEAM) {
            Ok(t) => t,
            Err(e) => {
                return Response::Error {
                    ok: false,
                    error: format!("failed to initialize TinyASR transcription: {e}"),
                };
            }
        };

    let clean_hotwords = sanitize_hotwords(hotwords);
    if !clean_hotwords.is_empty() {
        let refs: Vec<&str> = clean_hotwords.iter().map(String::as_str).collect();
        tr.set_context_phrases(&refs, tinyasr::DEFAULT_CONTEXT_SCORE);
    }

    for chunk in samples.chunks(CHUNK_SAMPLES) {
        tr.push(chunk);
    }
    tr.finish();

    let words: Vec<WordOut> = tr
        .flatten()
        .map(|w: Word| WordOut {
            text: w.text,
            start: w.start,
            end: w.end,
            join: w.join,
        })
        .collect();
    let transcribe_ms = t_tr.elapsed().as_secs_f64() * 1000.0;

    Response::Transcribe {
        ok: true,
        words,
        detected_language,
        no_speech_by_lid: false,
        load_ms: round_ms(load_ms),
        transcribe_ms: round_ms(transcribe_ms),
    }
}

fn write_response(stdout: &mut impl Write, resp: &Response) -> io::Result<()> {
    let line = serde_json::to_string(resp).map_err(io::Error::other)?;
    stdout.write_all(line.as_bytes())?;
    stdout.write_all(b"\n")?;
    stdout.flush()
}

fn main() {
    let stdin = io::stdin();
    let stdout = io::stdout();
    let mut out = io::BufWriter::new(stdout.lock());
    let mut state = WorkerState::default();

    for line_res in stdin.lock().lines() {
        let line = match line_res {
            Ok(l) => l,
            Err(_) => break,
        };
        let trimmed = line.trim();
        if trimmed.is_empty() {
            continue;
        }
        let req: Request = match serde_json::from_str(trimmed) {
            Ok(r) => r,
            Err(e) => {
                let _ = write_response(
                    &mut out,
                    &Response::Error {
                        ok: false,
                        error: format!("invalid request JSON: {e}"),
                    },
                );
                continue;
            }
        };

        match req {
            Request::Health => {
                if write_response(
                    &mut out,
                    &Response::Health {
                        ok: true,
                        worker_version: env!("CARGO_PKG_VERSION"),
                        tinyasr_rev: TINYASR_REV,
                    },
                )
                .is_err()
                {
                    break;
                }
            }
            Request::Transcribe(tr_req) => {
                let resp = handle_transcribe(&mut state, &tr_req);
                if write_response(&mut out, &resp).is_err() {
                    break;
                }
            }
            Request::Shutdown => {
                let _ = write_response(&mut out, &Response::Ack { ok: true });
                break;
            }
        }
    }
}
