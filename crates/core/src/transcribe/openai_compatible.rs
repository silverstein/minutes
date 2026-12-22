//! Explicit, batch-only uploads. No retries, redirects, or engine fallback.
use super::{
    Config, DecodeHints, FilterStats, TranscribeError, TranscribeResult, TranscriptSegment,
};
use crate::search::{read_authorized_meeting, AuthorizedMeetingSnapshot};
use serde::Deserialize;
use std::path::Path;
use std::time::Duration;
use zeroize::Zeroizing;

fn failed(message: &str) -> TranscribeError {
    TranscribeError::TranscriptionFailed(format!(
        "Remote batch transcription: {message}. Recording and stems are preserved; no retry or fallback was attempted"
    ))
}

fn endpoint(config: &Config) -> Result<(String, String, bool), TranscribeError> {
    let base = config
        .transcription
        .openai_compatible_base_url
        .trim()
        .trim_end_matches('/');
    let uri: ureq::http::Uri = base.parse().map_err(|_| failed("invalid base URL"))?;
    let host = uri
        .host()
        .filter(|s| !s.is_empty())
        .ok_or_else(|| failed("base URL needs a host"))?;
    if uri.authority().is_some_and(|a| a.as_str().contains('@'))
        || uri.query().is_some()
        || base.contains('#')
    {
        return Err(failed(
            "base URL must not contain credentials, query, or fragment",
        ));
    }
    let local = matches!(host, "localhost" | "127.0.0.1" | "[::1]" | "::1");
    if uri.scheme_str() != Some("https") && !(local && uri.scheme_str() == Some("http")) {
        return Err(failed("use HTTPS, or HTTP on loopback for a local server"));
    }
    let url = if base.ends_with("/audio/transcriptions") {
        base.to_owned()
    } else {
        format!("{base}/audio/transcriptions")
    };
    Ok((url, host.to_owned(), local))
}

pub(crate) fn remote_destination(config: &Config) -> Option<String> {
    if !config
        .transcription
        .engine
        .eq_ignore_ascii_case("openai-compatible")
    {
        return None;
    }
    endpoint(config).ok().map(|(url, _, _)| url)
}

fn check_current_destination(config: &Config) -> Result<(), TranscribeError> {
    let current = Config::load_strict()
        .map_err(|_| failed("egress policy refused: cannot read current settings"))?;
    let destination = remote_destination(config);
    if destination.is_none()
        || remote_destination(&current) != destination
        || current.transcription.openai_compatible_api_key_env
            != config.transcription.openai_compatible_api_key_env
    {
        return Err(failed("egress policy refused: remote settings changed"));
    }
    Ok(())
}

pub(crate) fn authorize_queued_upload(
    policy: Option<&crate::sensitive::RecordingPolicy>,
    config: &Config,
) -> Result<(), TranscribeError> {
    let policy = policy
        .ok_or_else(|| failed("egress policy refused: capture-time restriction is unknown"))?;
    if !policy.capture_enabled
        || policy.sensitivity != crate::markdown::Sensitivity::Normal
        || policy.remote_destination.is_none()
        || policy.remote_destination != remote_destination(config)
    {
        return Err(failed(
            "egress policy refused: capture did not authorize this destination",
        ));
    }
    check_current_destination(config)
}

fn api_key(config: &Config, local: bool) -> Result<Option<Zeroizing<String>>, TranscribeError> {
    let name = config.transcription.openai_compatible_api_key_env.trim();
    if name.is_empty() && local {
        return Ok(None);
    }
    if name.is_empty()
        || !name
            .bytes()
            .enumerate()
            .all(|(i, c)| c == b'_' || c.is_ascii_alphabetic() || (i > 0 && c.is_ascii_digit()))
    {
        return Err(failed(
            "set openai_compatible_api_key_env to an environment variable name",
        ));
    }
    let key = Zeroizing::new(
        std::env::var(name)
            .map_err(|_| failed("configured API key environment variable is missing"))?,
    );
    if key.trim().is_empty() || key.contains(['\r', '\n']) {
        return Err(failed(
            "configured API key environment variable is empty or invalid",
        ));
    }
    Ok(Some(key))
}

/// Configuration-only health check: never probes an endpoint or prints a key.
pub fn remote_transcription_status(config: &Config) -> Result<(), String> {
    let check = || {
        let (_, _, local) = endpoint(config)?;
        api_key(config, local)?;
        multipart_parts(config)?;
        Ok::<_, TranscribeError>(())
    };
    check().map_err(|e| e.to_string())
}

/// Validate an endpoint without connecting, returning only its host.
/// Desktop settings use this before persisting a URL so credentials cannot
/// accidentally be saved in URL userinfo or a query string.
pub fn remote_transcription_host(config: &Config) -> Result<String, String> {
    endpoint(config)
        .map(|(_, host, _)| host)
        .map_err(|e| e.to_string())
}

/// Shared health/settings/consent wording. Only a parsed host is displayed.
pub fn remote_transcription_notice(config: &Config) -> String {
    let host = remote_transcription_host(config)
        .unwrap_or_else(|_| "an invalid endpoint (uploads blocked)".into());
    format!("Batch transcription is remote: audio is sent to {host}. Live transcript and dictation stay local. Unclassified or restricted recordings cannot be uploaded.")
}

/// Policy from the original recording travels with every prepared stem.
#[derive(Debug, Clone)]
pub(super) enum AudioPolicy {
    Meeting(Box<AuthorizedMeetingSnapshot>),
    Job {
        path: std::path::PathBuf,
        content: Vec<u8>,
        meeting: Option<Box<AuthorizedMeetingSnapshot>>,
    },
}

impl PartialEq for AudioPolicy {
    fn eq(&self, other: &Self) -> bool {
        match (self, other) {
            (Self::Meeting(a), Self::Meeting(b)) => a.path == b.path && a.content == b.content,
            (
                Self::Job {
                    path: a,
                    content: ac,
                    meeting: am,
                },
                Self::Job {
                    path: b,
                    content: bc,
                    meeting: bm,
                },
            ) => {
                a == b
                    && ac == bc
                    && am.as_ref().map(|s| (&s.path, &s.content))
                        == bm.as_ref().map(|s| (&s.path, &s.content))
            }
            _ => false,
        }
    }
}
impl Eq for AudioPolicy {}

// Match the queue's active-first lookup, but never let corrupt or unreadable
// active metadata revive an older upload grant from the archive.
fn job_policy_path(id: &str) -> Option<std::path::PathBuf> {
    let active = crate::jobs::job_path(id);
    match std::fs::symlink_metadata(&active) {
        Ok(meta) => meta.is_file().then_some(active),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
            let archive = crate::jobs::job_archive_path(id);
            if !std::fs::symlink_metadata(archive.parent()?).ok()?.is_dir() {
                return None;
            }
            std::fs::symlink_metadata(&archive)
                .ok()?
                .is_file()
                .then_some(archive)
        }
        Err(_) => None,
    }
}

impl AudioPolicy {
    fn reauthorize(&self, config: &Config) -> Result<(), TranscribeError> {
        check_current_destination(config)?;
        let valid = match self {
            Self::Meeting(snapshot) => snapshot.reauthorize_exact(config, false).is_ok(),
            Self::Job {
                path,
                content,
                meeting,
            } => {
                let current = path
                    .file_stem()
                    .and_then(|id| id.to_str())
                    .and_then(job_policy_path);
                current.as_ref() == Some(path)
                    && std::fs::read(path).is_ok_and(|bytes| bytes == *content)
                    && meeting
                        .as_ref()
                        .is_none_or(|policy| policy.reauthorize_exact(config, false).is_ok())
            }
        };
        if valid {
            Ok(())
        } else {
            Err(failed("egress policy changed or became unavailable"))
        }
    }
}

pub(super) fn authorize_audio(
    audio: &Path,
    config: &Config,
) -> Result<AudioPolicy, TranscribeError> {
    // Check the original namespace before preparation canonicalizes or repairs
    // a stem. Missing siblings are normal; dangling links are not.
    let group = if crate::jobs::native_stem_role(audio).is_some() {
        audio.with_extension("")
    } else {
        audio.to_owned()
    };
    for path in [
        audio,
        &group.with_extension("voice.wav"),
        &group.with_extension("system.wav"),
    ] {
        match std::fs::symlink_metadata(path) {
            Ok(metadata) if metadata.is_file() => (),
            Err(e) if path != audio && e.kind() == std::io::ErrorKind::NotFound => (),
            _ => {
                return Err(failed(
                    "egress policy refused: audio or stem is not a regular file",
                ))
            }
        }
    }
    // Only exact job audio (including its named stems) can use a job policy.
    // Unknown job metadata must never fall through to a nearby Markdown file.
    let jobs_dir = crate::jobs::jobs_dir();
    let in_jobs = |path: &Path| {
        path.parent().is_some_and(|parent| {
            parent == jobs_dir
                || parent
                    .canonicalize()
                    .ok()
                    .zip(jobs_dir.canonicalize().ok())
                    .is_some_and(|(a, b)| a == b)
        })
    };
    if in_jobs(audio) {
        let stem = audio.file_stem().and_then(|s| s.to_str()).unwrap_or("");
        let id = stem
            .strip_suffix(".voice")
            .or_else(|| stem.strip_suffix(".system"))
            .unwrap_or(stem);
        let path = job_policy_path(id)
            .ok_or_else(|| failed("egress policy refused: job policy is unavailable"))?;
        let content = std::fs::read(&path)
            .map_err(|_| failed("egress policy refused: job policy is unavailable"))?;
        let job: crate::jobs::ProcessingJob = serde_json::from_slice(&content)
            .map_err(|_| failed("egress policy refused: job policy is malformed"))?;
        let original = Path::new(&job.audio_path);
        // Compare directories by identity after checking the actual input and
        // sibling stems above. Never resolve a symlink in the filename itself.
        let matches_audio = in_jobs(original)
            && [
                original.to_path_buf(),
                original.with_extension("voice.wav"),
                original.with_extension("system.wav"),
            ]
            .iter()
            .any(|p| p.file_name() == audio.file_name());
        if job.id != id || !matches_audio {
            return Err(failed(
                "egress policy refused: job audio binding does not match",
            ));
        }
        authorize_queued_upload(job.recording_policy.as_ref(), config)?;
        // A saved artifact may have been restricted since capture. Its live
        // policy is an additional veto, never a way to authorize an unknown job.
        let meeting = job
            .output_path
            .as_deref()
            .map(|path| read_meeting_policy(Path::new(path), config).map(Box::new))
            .transpose()?;
        return Ok(AudioPolicy::Job {
            path,
            content,
            meeting,
        });
    }
    // Preserved native-call survivors share the capture group's Markdown even
    // when its MOV anchor was lost. Do not fall back to a stem-local policy.
    let policy_path = if crate::jobs::native_stem_role(audio).is_some() {
        audio.with_extension("").with_extension("md")
    } else {
        audio.with_extension("md")
    };
    // Existing recordings still use the normal-only active-corpus gate.
    read_meeting_policy(&policy_path, config)
        .map(|snapshot| AudioPolicy::Meeting(Box::new(snapshot)))
}

fn read_meeting_policy(
    path: &Path,
    config: &Config,
) -> Result<AuthorizedMeetingSnapshot, TranscribeError> {
    let snapshot = read_authorized_meeting(path, config, false)
        .map_err(|_| failed("egress policy refused: normal-sensitivity recording policy is required before transcription"))?;
    if snapshot.frontmatter.capture == Some(crate::markdown::CapturePolicy::None) {
        return Err(failed(
            "egress policy refused: conversation has capture disabled",
        ));
    }
    Ok(snapshot)
}

const BOUNDARY: &str = "minutes-audio-transcription-boundary";

fn multipart_parts(config: &Config) -> Result<(Vec<u8>, Vec<u8>, usize), TranscribeError> {
    let model = config.transcription.openai_compatible_model.trim();
    if model.is_empty() || model.contains(['\r', '\n']) || model.contains(BOUNDARY) {
        return Err(failed("openai_compatible_model is empty or invalid"));
    }
    let mut prefix = format!("--{BOUNDARY}\r\nContent-Disposition: form-data; name=\"model\"\r\n\r\n{model}\r\n--{BOUNDARY}\r\nContent-Disposition: form-data; name=\"response_format\"\r\n\r\nverbose_json\r\n");
    if let Some(language) = config
        .transcription
        .language
        .as_deref()
        .filter(|s| !s.is_empty() && *s != "auto")
    {
        if !language
            .bytes()
            .all(|c| c.is_ascii_alphabetic() || c == b'-')
        {
            return Err(failed("invalid transcription language"));
        }
        prefix.push_str(&format!("--{BOUNDARY}\r\nContent-Disposition: form-data; name=\"language\"\r\n\r\n{language}\r\n"));
    }
    prefix.push_str(&format!("--{BOUNDARY}\r\nContent-Disposition: form-data; name=\"file\"; filename=\"audio.wav\"\r\nContent-Type: audio/wav\r\n\r\n"));
    let suffix = format!("\r\n--{BOUNDARY}--\r\n").into_bytes();
    let max = config.transcription.openai_compatible_max_upload_bytes;
    // Bound allocation even for an accidentally enormous setting. WAV is
    // mono PCM16; include its 44-byte header and all multipart overhead.
    let capacity = max.checked_sub(prefix.len() + suffix.len() + 44).map(|n| n / 2)
        .filter(|n| *n > 0 && max <= 100_000_000)
        .ok_or_else(|| failed("openai_compatible_max_upload_bytes must fit a WAV plus multipart overhead and be at most 100 MB"))?;
    Ok((prefix.into_bytes(), suffix, capacity))
}

// Whisper verbose_json may use the full name instead of the token code.
// Match whisper.cpp g_lang (whisper-rs-sys 0.15) even in builds without Whisper.
fn whisper_language_code(value: &str) -> Option<String> {
    #[rustfmt::skip]
    const LANGUAGES: &[(&str, &str)] = &[
        ("af", "afrikaans"), ("am", "amharic"), ("ar", "arabic"), ("as", "assamese"),
        ("az", "azerbaijani"), ("ba", "bashkir"), ("be", "belarusian"), ("bg", "bulgarian"),
        ("bn", "bengali"), ("bo", "tibetan"), ("br", "breton"), ("bs", "bosnian"),
        ("ca", "catalan"), ("cs", "czech"), ("cy", "welsh"), ("da", "danish"),
        ("de", "german"), ("el", "greek"), ("en", "english"), ("es", "spanish"),
        ("et", "estonian"), ("eu", "basque"), ("fa", "persian"), ("fi", "finnish"),
        ("fo", "faroese"), ("fr", "french"), ("gl", "galician"), ("gu", "gujarati"),
        ("ha", "hausa"), ("haw", "hawaiian"), ("he", "hebrew"), ("hi", "hindi"),
        ("hr", "croatian"), ("ht", "haitian creole"), ("hu", "hungarian"),
        ("hy", "armenian"), ("id", "indonesian"), ("is", "icelandic"), ("it", "italian"),
        ("ja", "japanese"), ("jw", "javanese"), ("ka", "georgian"), ("kk", "kazakh"),
        ("km", "khmer"), ("kn", "kannada"), ("ko", "korean"), ("la", "latin"),
        ("lb", "luxembourgish"), ("ln", "lingala"), ("lo", "lao"), ("lt", "lithuanian"),
        ("lv", "latvian"), ("mg", "malagasy"), ("mi", "maori"), ("mk", "macedonian"),
        ("ml", "malayalam"), ("mn", "mongolian"), ("mr", "marathi"), ("ms", "malay"),
        ("mt", "maltese"), ("my", "myanmar"), ("ne", "nepali"), ("nl", "dutch"),
        ("nn", "nynorsk"), ("no", "norwegian"), ("oc", "occitan"), ("pa", "punjabi"),
        ("pl", "polish"), ("ps", "pashto"), ("pt", "portuguese"), ("ro", "romanian"),
        ("ru", "russian"), ("sa", "sanskrit"), ("sd", "sindhi"), ("si", "sinhala"),
        ("sk", "slovak"), ("sl", "slovenian"), ("sn", "shona"), ("so", "somali"),
        ("sq", "albanian"), ("sr", "serbian"), ("su", "sundanese"), ("sv", "swedish"),
        ("sw", "swahili"), ("ta", "tamil"), ("te", "telugu"), ("tg", "tajik"),
        ("th", "thai"), ("tk", "turkmen"), ("tl", "tagalog"), ("tr", "turkish"),
        ("tt", "tatar"), ("uk", "ukrainian"), ("ur", "urdu"), ("uz", "uzbek"),
        ("vi", "vietnamese"), ("yi", "yiddish"), ("yo", "yoruba"), ("yue", "cantonese"),
        ("zh", "chinese"),
    ];
    let value = value.trim();
    LANGUAGES.iter().find_map(|&(code, name)| {
        (value.eq_ignore_ascii_case(code) || value.eq_ignore_ascii_case(name))
            .then(|| code.to_owned())
    })
}

#[derive(Deserialize)]
struct Response {
    segments: Vec<Segment>,
    language: Option<String>,
}
#[derive(Deserialize)]
struct Segment {
    start: f64,
    end: f64,
    text: String,
}

pub(super) fn transcribe(
    audio: &Path,
    config: &Config,
    hints: &DecodeHints,
) -> Result<TranscribeResult, TranscribeError> {
    let (url, _, local) = endpoint(config)?;
    let key = api_key(config, local)?;
    let (prefix, suffix, capacity) = multipart_parts(config)?;
    let policy = if let Some(policy) = &hints.remote_policy {
        policy.clone()
    } else {
        std::sync::Arc::new(authorize_audio(audio, config)?)
    };
    policy.reauthorize(config)?;
    let samples =
        super::load_audio_samples_with_format(audio, hints.audio_format_extension(), config)?;
    if samples.is_empty() {
        return Err(failed("audio is empty"));
    }
    let mut builder = ureq::config::Config::builder();
    if local {
        builder = builder.proxy(None);
    }
    let agent = ureq::Agent::new_with_config(
        builder
            .timeout_global(Some(Duration::from_secs(120)))
            .max_redirects(0)
            .http_status_as_error(false)
            .build(),
    );
    let mut segments = Vec::new();
    let mut detected_language = None;
    for (index, chunk) in samples.chunks(capacity).enumerate() {
        let mut body = prefix.clone();
        super::write_wav_16k_mono_to_writer(&mut body, chunk)?;
        body.extend_from_slice(&suffix);
        let mut request = agent.post(&url).header(
            "Content-Type",
            format!("multipart/form-data; boundary={BOUNDARY}"),
        );
        let auth = key
            .as_ref()
            .map(|key| Zeroizing::new(format!("Bearer {}", key.as_str())));
        if let Some(auth) = &auth {
            let mut header = ureq::http::HeaderValue::from_str(auth.as_str())
                .map_err(|_| failed("invalid API key header"))?;
            header.set_sensitive(true);
            request = request.header("Authorization", header);
        }
        // Final live check for EVERY upload, including the second stem/chunk.
        policy.reauthorize(config)?;
        let mut response = request
            .send(body.as_slice())
            .map_err(|_| failed("request failed (check endpoint and network)"))?;
        if !response.status().is_success() {
            return Err(failed(&format!(
                "endpoint returned HTTP {}",
                response.status().as_u16()
            )));
        }
        let response: Response = response
            .body_mut()
            .with_config()
            .limit(8_000_000)
            .read_json()
            .map_err(|_| failed("invalid or oversized verbose_json response"))?;
        if let Some(key) = &key {
            if response
                .segments
                .iter()
                .any(|segment| segment.text.contains(key.as_str()))
                || response
                    .language
                    .as_deref()
                    .is_some_and(|language| language.contains(key.as_str()))
            {
                return Err(failed("credential echo in provider response"));
            }
        }
        let offset = (index * capacity) as f64 / 16000.0;
        let duration = chunk.len() as f64 / 16000.0;
        let mut previous = 0.0;
        for segment in response.segments {
            if !segment.start.is_finite()
                || !segment.end.is_finite()
                || segment.start < previous
                || segment.end < segment.start
                || segment.end > duration + 0.01
            {
                return Err(failed(
                    "invalid segment timestamps in verbose_json response",
                ));
            }
            previous = segment.start;
            if !segment.text.trim().is_empty() {
                segments.push(TranscriptSegment {
                    start: offset + segment.start,
                    end: offset + segment.end,
                    text: segment.text.trim().to_owned(),
                    words: Vec::new(),
                });
            }
        }
        if detected_language.is_none() {
            detected_language = response.language.as_deref().and_then(whisper_language_code);
        }
    }
    let words = segments
        .iter()
        .map(|s| s.text.split_whitespace().count())
        .sum::<usize>();
    if words == 0 || words < config.transcription.min_words {
        // A valid no-speech response is an empty source, not a provider
        // failure. Independent call stems can retain speech from the other
        // source; transport, timestamp and policy errors remain fatal.
        return Err(TranscribeError::EmptyTranscript(
            config.transcription.min_words,
        ));
    }
    let text = segments
        .iter()
        .map(|s| {
            let secs = s.start.floor() as u64;
            format!("[{}:{:02}] {}\n", secs / 60, secs % 60, s.text)
        })
        .collect::<String>();
    Ok(TranscribeResult {
        text,
        stats: FilterStats {
            audio_duration_secs: samples.len() as f64 / 16000.0,
            samples_after_silence_strip: samples.len(),
            raw_segments: segments.len(),
            after_no_speech_filter: segments.len(),
            after_dedup: segments.len(),
            after_interleaved: segments.len(),
            after_script_filter: segments.len(),
            after_noise_markers: segments.len(),
            after_trailing_trim: segments.len(),
            final_words: words,
            ..Default::default()
        },
        segments,
        acoustic_confidence: Vec::new(),
        detected_language,
    })
}

#[cfg(test)]
mod tests;
