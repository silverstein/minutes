//! Offline transducer recognizer over the sherpa-onnx C API.
//!
//! macOS builds link sherpa-onnx 1.13.x directly, and sherpa-rs only ships
//! bindings for 1.12.x. The two layouts differ (the model config structs grew,
//! and they are nested by value), so this module covers the one offline call
//! path the plugin uses against bindings generated from the 1.13.x headers.

use crate::sys;
use std::ffi::{CStr, CString};

pub struct TransducerConfig {
    pub encoder: String,
    pub decoder: String,
    pub joiner: String,
    pub tokens: String,
    pub num_threads: i32,
    pub decoding_method: String,
    pub model_type: String,
    pub debug: bool,
}

impl Default for TransducerConfig {
    fn default() -> Self {
        Self {
            encoder: String::new(),
            decoder: String::new(),
            joiner: String::new(),
            tokens: String::new(),
            num_threads: 1,
            decoding_method: "greedy_search".into(),
            model_type: String::new(),
            debug: false,
        }
    }
}

pub struct TransducerRecognizer {
    recognizer: *const sys::SherpaOnnxOfflineRecognizer,
}

pub struct TimedTranscript {
    pub text: String,
    pub tokens: Vec<String>,
    pub timestamps: Vec<f32>,
    pub durations: Vec<f32>,
}

impl TransducerRecognizer {
    pub fn new(cfg: TransducerConfig) -> Result<Self, String> {
        let c = |value: &str, what: &str| {
            CString::new(value).map_err(|_| format!("{what} contained an interior null"))
        };
        let encoder = c(&cfg.encoder, "encoder path")?;
        let decoder = c(&cfg.decoder, "decoder path")?;
        let joiner = c(&cfg.joiner, "joiner path")?;
        let tokens = c(&cfg.tokens, "tokens path")?;
        let provider = c("cpu", "provider")?;
        let model_type = c(&cfg.model_type, "model type")?;
        let decoding_method = c(&cfg.decoding_method, "decoding method")?;

        // The C API treats a zeroed config as its baseline, so only the fields
        // this model family needs are set; every other model family stays null.
        let mut config: sys::SherpaOnnxOfflineRecognizerConfig = unsafe { std::mem::zeroed() };
        config.feat_config.sample_rate = 16_000;
        config.feat_config.feature_dim = 80;
        config.model_config.transducer.encoder = encoder.as_ptr();
        config.model_config.transducer.decoder = decoder.as_ptr();
        config.model_config.transducer.joiner = joiner.as_ptr();
        config.model_config.tokens = tokens.as_ptr();
        config.model_config.num_threads = cfg.num_threads;
        config.model_config.provider = provider.as_ptr();
        config.model_config.debug = i32::from(cfg.debug);
        config.model_config.model_type = model_type.as_ptr();
        config.decoding_method = decoding_method.as_ptr();
        config.max_active_paths = 4;

        let recognizer = unsafe { sys::SherpaOnnxCreateOfflineRecognizer(&config) };
        if recognizer.is_null() {
            return Err("sherpa-onnx rejected the transducer model".to_string());
        }
        Ok(Self { recognizer })
    }

    /// Decode one window with its own stream, so windows never share state.
    pub fn transcribe(&mut self, sample_rate: u32, samples: &[f32]) -> String {
        self.transcribe_timed(sample_rate, samples).text
    }

    /// Decode one window and return text plus parallel token timestamps/durations.
    pub fn transcribe_timed(&mut self, sample_rate: u32, samples: &[f32]) -> TimedTranscript {
        unsafe {
            let stream = sys::SherpaOnnxCreateOfflineStream(self.recognizer);
            if stream.is_null() {
                return TimedTranscript {
                    text: String::new(),
                    tokens: Vec::new(),
                    timestamps: Vec::new(),
                    durations: Vec::new(),
                };
            }
            sys::SherpaOnnxAcceptWaveformOffline(
                stream,
                sample_rate as i32,
                samples.as_ptr(),
                samples.len() as i32,
            );
            sys::SherpaOnnxDecodeOfflineStream(self.recognizer, stream);
            let result = sys::SherpaOnnxGetOfflineStreamResult(stream);
            let mut out = TimedTranscript {
                text: String::new(),
                tokens: Vec::new(),
                timestamps: Vec::new(),
                durations: Vec::new(),
            };
            if !result.is_null() {
                if !(*result).text.is_null() {
                    out.text = CStr::from_ptr((*result).text)
                        .to_string_lossy()
                        .into_owned();
                }
                let count = (*result).count.max(0) as usize;
                if count > 0 && !(*result).tokens_arr.is_null() && !(*result).timestamps.is_null() {
                    let tokens_slice = std::slice::from_raw_parts((*result).tokens_arr, count);
                    let timestamps_slice = std::slice::from_raw_parts((*result).timestamps, count);
                    out.tokens.reserve(count);
                    out.timestamps.reserve(count);
                    for i in 0..count {
                        let tok_ptr = tokens_slice[i];
                        let tok = if tok_ptr.is_null() {
                            String::new()
                        } else {
                            CStr::from_ptr(tok_ptr).to_string_lossy().into_owned()
                        };
                        out.tokens.push(tok);
                        out.timestamps.push(timestamps_slice[i]);
                    }
                    if !(*result).durations.is_null() {
                        let durations_slice =
                            std::slice::from_raw_parts((*result).durations, count);
                        out.durations.extend_from_slice(durations_slice);
                    }
                }
                sys::SherpaOnnxDestroyOfflineRecognizerResult(result);
            }
            sys::SherpaOnnxDestroyOfflineStream(stream);
            out
        }
    }
}

impl Drop for TransducerRecognizer {
    fn drop(&mut self) {
        unsafe { sys::SherpaOnnxDestroyOfflineRecognizer(self.recognizer) };
    }
}
