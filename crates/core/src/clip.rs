//! Composable audio clip primitive (`minutes clip`, RFC 0009 v0.43).
//!
//! Slices a timestamp range out of a saved meeting's retained audio (or a
//! local WAV file) into a new, valid WAV so a harness or a person can listen
//! to the exact moment behind a transcript line.
//!
//! Hard rules:
//!
//! - **Restricted audio is never sliced or exported.** A meeting whose
//!   frontmatter says `capture: none` or `sensitivity: restricted` (or whose
//!   privacy fields cannot be read with certainty), a WAV whose sibling
//!   meeting is restricted, and anything under `~/.minutes/restricted/` are
//!   refused before a single sample is read.
//! - **Honest missing audio.** Raw audio is often pruned by retention cleanup
//!   or deleted by hand to save space. When it is gone, the error says so and
//!   points at the transcript instead of failing vaguely.
//! - **Atomic output.** The clip is written to a sibling temp file, synced,
//!   and renamed into place; an existing output file is never overwritten.
//!
//! Only WAV sources are decoded (in-process via `hound`). Compressed or
//! container audio (e.g. a native call `.mov`) is reported as unsupported
//! rather than decoded in-process; see the audio-decode worker notes in
//! `CLAUDE.md` for why untrusted containers stay out of this process.

use crate::config::Config;
use crate::markdown::split_frontmatter;
use crate::workspace::{HarnessWorkspace, SessionLifecycle};
use serde::{Deserialize, Serialize};
use std::fs;
use std::io::{BufReader, BufWriter};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};

/// Largest meeting Markdown file read to check its privacy fields.
const MAX_MEETING_BYTES: u64 = 64 * 1024 * 1024;
/// Subdirectory of the workspace's `live/` that receives default clip output
/// while a non-restricted session is active.
const LIVE_ARTIFACTS_DIR: &str = "artifacts";

/// Errors from resolving, validating, or writing an audio clip.
#[derive(Debug, thiserror::Error)]
pub enum ClipError {
    /// The range or timestamp text could not be parsed or is inverted.
    #[error("invalid clip range: {0}")]
    InvalidRange(String),
    /// The range starts at or beyond the end of the audio.
    #[error(
        "clip starts at {start} but the audio is only {duration} long",
        start = format_ms(*.start_ms),
        duration = format_ms(*.duration_ms)
    )]
    RangeOutOfBounds {
        /// Requested start, in milliseconds.
        start_ms: u64,
        /// Audio duration, in milliseconds.
        duration_ms: u64,
    },
    /// No meeting or audio file matched the target.
    #[error("no meeting or audio file found matching: {0}")]
    NotFound(String),
    /// The meeting (or the audio's meeting) is restricted.
    #[error(
        "{path} is restricted (capture: none or sensitivity: restricted). Minutes never slices or exports restricted audio.",
        path = .path.display()
    )]
    Restricted {
        /// Meeting or audio path that was refused.
        path: PathBuf,
    },
    /// The meeting's privacy fields could not be read with certainty, so the
    /// clip is refused (fail closed).
    #[error(
        "could not verify the privacy of {path} ({reason}); refusing to export its audio",
        path = .path.display()
    )]
    PolicyUncertain {
        /// Meeting path.
        path: PathBuf,
        /// What could not be verified.
        reason: String,
    },
    /// The meeting exists but its raw audio is no longer on disk.
    #[error(
        "the raw audio for {meeting} is no longer on disk (expected {expected}). Minutes keeps the transcript and notes, but raw recordings can be removed by audio retention cleanup (`minutes cleanup --apply`) or deleted by hand to save space, so this moment can no longer be clipped. Quote the transcript timestamps instead.",
        meeting = .meeting.display(),
        expected = .expected.display()
    )]
    MissingAudio {
        /// Meeting Markdown path.
        meeting: PathBuf,
        /// Audio path Minutes looked for.
        expected: PathBuf,
    },
    /// The source audio is not a WAV file.
    #[error(
        "{path} is not a WAV file; `minutes clip` slices WAV audio only",
        path = .path.display()
    )]
    UnsupportedFormat {
        /// Source audio path.
        path: PathBuf,
    },
    /// The output path is unusable (exists, wrong extension, missing parent).
    #[error("clip output {path}: {reason}", path = .path.display())]
    Output {
        /// Requested output path.
        path: PathBuf,
        /// Why it was refused.
        reason: String,
    },
    /// The WAV could not be decoded or encoded.
    #[error("WAV error at {path}: {message}", path = .path.display())]
    Wav {
        /// File being read or written.
        path: PathBuf,
        /// Decoder/encoder message.
        message: String,
    },
    /// Filesystem failure.
    #[error("clip I/O at {path}: {source}", path = .path.display())]
    Io {
        /// Path being read or written.
        path: PathBuf,
        /// Underlying error.
        #[source]
        source: std::io::Error,
    },
}

fn io_err(path: &Path) -> impl FnOnce(std::io::Error) -> ClipError + '_ {
    move |source| ClipError::Io {
        path: path.to_path_buf(),
        source,
    }
}

fn wav_err(path: &Path) -> impl FnOnce(hound::Error) -> ClipError + '_ {
    move |error| match error {
        hound::Error::IoError(source) => ClipError::Io {
            path: path.to_path_buf(),
            source,
        },
        other => ClipError::Wav {
            path: path.to_path_buf(),
            message: other.to_string(),
        },
    }
}

// ── Ranges ────────────────────────────────────────────────────────────────

/// A half-open time range `[start_ms, end_ms)` in milliseconds.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct ClipRange {
    /// Start, in milliseconds from the beginning of the audio.
    pub start_ms: u64,
    /// End, in milliseconds from the beginning of the audio.
    pub end_ms: u64,
}

impl ClipRange {
    /// A validated range; `start_ms` must be strictly before `end_ms`.
    pub fn new(start_ms: u64, end_ms: u64) -> Result<Self, ClipError> {
        if end_ms <= start_ms {
            return Err(ClipError::InvalidRange(format!(
                "end {} must be after start {}",
                format_ms(end_ms),
                format_ms(start_ms)
            )));
        }
        Ok(Self { start_ms, end_ms })
    }

    /// Parse `START-END`, where each side is seconds (`85`, `85.5`),
    /// `MM:SS`, or `HH:MM:SS` (seconds may carry a fraction).
    pub fn parse(raw: &str) -> Result<Self, ClipError> {
        let (start, end) = raw.trim().split_once('-').ok_or_else(|| {
            ClipError::InvalidRange(format!(
                "{raw:?} is not START-END (e.g. 01:25-01:45, 00:01:25-00:01:45, or 85-105)"
            ))
        })?;
        Self::new(parse_timestamp(start)?, parse_timestamp(end)?)
    }

    /// Build a range from either a positional `START-END` or explicit
    /// `--start` / `--end` values (never both).
    pub fn from_parts(
        range: Option<&str>,
        start: Option<&str>,
        end: Option<&str>,
    ) -> Result<Self, ClipError> {
        match (range, start, end) {
            (Some(range), None, None) => Self::parse(range),
            (None, Some(start), Some(end)) => {
                Self::new(parse_timestamp(start)?, parse_timestamp(end)?)
            }
            (Some(_), _, _) => Err(ClipError::InvalidRange(
                "give either a START-END range or --start/--end, not both".into(),
            )),
            (None, _, _) => Err(ClipError::InvalidRange(
                "a clip needs a START-END range or both --start and --end".into(),
            )),
        }
    }

    /// Requested length in milliseconds.
    pub fn duration_ms(&self) -> u64 {
        self.end_ms - self.start_ms
    }
}

/// Parse one timestamp (`85`, `85.25`, `01:25`, `1:02:03.5`) into
/// milliseconds. Minutes and seconds fields after the first must be `< 60`.
pub fn parse_timestamp(raw: &str) -> Result<u64, ClipError> {
    let raw = raw.trim();
    let invalid = || ClipError::InvalidRange(format!("{raw:?} is not a timestamp"));
    if raw.is_empty() {
        return Err(invalid());
    }
    let parts: Vec<&str> = raw.split(':').collect();
    if parts.len() > 3 {
        return Err(invalid());
    }
    let (whole, last) = parts.split_at(parts.len() - 1);
    let seconds_ms = parse_seconds_ms(last[0]).ok_or_else(invalid)?;
    if !whole.is_empty() && seconds_ms >= 60_000 {
        return Err(ClipError::InvalidRange(format!(
            "{raw:?}: seconds must be below 60"
        )));
    }
    let mut total_ms = seconds_ms;
    for (index, part) in whole.iter().rev().enumerate() {
        if part.is_empty() || !part.bytes().all(|b| b.is_ascii_digit()) {
            return Err(invalid());
        }
        let value: u64 = part.parse().map_err(|_| invalid())?;
        // Minutes sit directly before seconds; in HH:MM:SS they must be < 60.
        if index == 0 && whole.len() == 2 && value >= 60 {
            return Err(ClipError::InvalidRange(format!(
                "{raw:?}: minutes must be below 60"
            )));
        }
        let unit_ms: u64 = if index == 0 { 60_000 } else { 3_600_000 };
        total_ms = value
            .checked_mul(unit_ms)
            .and_then(|ms| ms.checked_add(total_ms))
            .ok_or_else(invalid)?;
    }
    Ok(total_ms)
}

/// `SS` or `SS.fff` (non-negative, digits only) → milliseconds.
fn parse_seconds_ms(raw: &str) -> Option<u64> {
    let (int, frac) = match raw.split_once('.') {
        Some((int, frac)) => (int, frac),
        None => (raw, ""),
    };
    if int.is_empty() && frac.is_empty() {
        return None;
    }
    if !int.bytes().all(|b| b.is_ascii_digit()) || !frac.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    let whole: u64 = if int.is_empty() { 0 } else { int.parse().ok()? };
    // Millisecond precision: round anything finer.
    let mut frac_ms = 0u64;
    for (i, digit) in frac.bytes().take(3).enumerate() {
        frac_ms += u64::from(digit - b'0') * 10u64.pow(2 - i as u32);
    }
    if frac.as_bytes().get(3).is_some_and(|d| *d >= b'5') {
        frac_ms += 1;
    }
    whole.checked_mul(1000)?.checked_add(frac_ms)
}

/// `HH:MM:SS.mmm` rendering used in messages and default file names.
pub fn format_ms(ms: u64) -> String {
    let total = ms / 1000;
    let millis = ms % 1000;
    let base = format!(
        "{:02}:{:02}:{:02}",
        total / 3600,
        (total % 3600) / 60,
        total % 60
    );
    if millis == 0 {
        base
    } else {
        format!("{base}.{millis:03}")
    }
}

// ── Source resolution and privacy ─────────────────────────────────────────

/// The audio a clip is cut from.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct ClipSource {
    /// WAV file to slice.
    pub audio: PathBuf,
    /// Saved meeting the audio belongs to, when known.
    pub meeting: Option<PathBuf>,
}

/// Resolve `target` (meeting Markdown path, meeting slug, or WAV path) into
/// a clip source, refusing restricted meetings and reporting missing audio.
pub fn resolve_source(target: &str, config: &Config) -> Result<ClipSource, ClipError> {
    resolve_source_in(target, config, &Config::minutes_dir().join("restricted"))
}

/// [`resolve_source`] with an explicit restricted-data directory (tests).
pub fn resolve_source_in(
    target: &str,
    config: &Config,
    restricted_dir: &Path,
) -> Result<ClipSource, ClipError> {
    let trimmed = target.trim();
    if trimmed.is_empty() {
        return Err(ClipError::NotFound(target.to_string()));
    }
    let direct = Path::new(trimmed);
    let candidate = if direct.is_file() {
        direct.to_path_buf()
    } else if direct.exists() {
        return Err(ClipError::NotFound(format!("{trimmed} (not a file)")));
    } else {
        crate::search::resolve_slug(trimmed, config)
            .ok_or_else(|| ClipError::NotFound(trimmed.to_string()))?
    };
    refuse_restricted_location(&candidate, restricted_dir)?;

    if has_extension(&candidate, &["md", "markdown"]) {
        ensure_meeting_unrestricted(&candidate)?;
        let wav = candidate.with_extension("wav");
        if wav.is_file() {
            refuse_restricted_location(&wav, restricted_dir)?;
            return Ok(ClipSource {
                audio: wav,
                meeting: Some(candidate),
            });
        }
        let mov = candidate.with_extension("mov");
        if mov.is_file() {
            return Err(ClipError::UnsupportedFormat { path: mov });
        }
        return Err(ClipError::MissingAudio {
            meeting: candidate,
            expected: wav,
        });
    }

    // Direct audio: honour the sibling meeting's privacy when one exists.
    let sibling = candidate.with_extension("md");
    let meeting = if sibling.is_file() {
        ensure_meeting_unrestricted(&sibling)?;
        Some(sibling)
    } else {
        None
    };
    if !has_extension(&candidate, &["wav", "wave"]) {
        return Err(ClipError::UnsupportedFormat { path: candidate });
    }
    Ok(ClipSource {
        audio: candidate,
        meeting,
    })
}

fn has_extension(path: &Path, allowed: &[&str]) -> bool {
    path.extension()
        .and_then(|ext| ext.to_str())
        .is_some_and(|ext| allowed.iter().any(|a| ext.eq_ignore_ascii_case(a)))
}

fn refuse_restricted_location(path: &Path, restricted_dir: &Path) -> Result<(), ClipError> {
    let Ok(restricted) = restricted_dir.canonicalize() else {
        return Ok(());
    };
    let resolved = path.canonicalize().map_err(io_err(path))?;
    if resolved.starts_with(&restricted) {
        return Err(ClipError::Restricted {
            path: path.to_path_buf(),
        });
    }
    Ok(())
}

/// Privacy of a meeting as declared in its frontmatter.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MeetingPrivacy {
    /// Normal meeting; its audio may be clipped.
    Normal,
    /// `capture: none` or `sensitivity: restricted`.
    Restricted,
}

/// Read a meeting's privacy fields, failing closed on anything uncertain
/// (unparseable frontmatter, null or unknown `sensitivity`, unknown `capture`).
pub fn meeting_privacy(content: &str) -> Result<MeetingPrivacy, String> {
    let (frontmatter, _) = split_frontmatter(content);
    if frontmatter.trim().is_empty() {
        return Ok(MeetingPrivacy::Normal);
    }
    let value: serde_yaml::Value = serde_yaml::from_str(frontmatter)
        .map_err(|error| format!("frontmatter is not valid YAML: {error}"))?;
    let Some(map) = value.as_mapping() else {
        return Err("frontmatter is not a mapping".into());
    };
    let field = |key: &str| map.get(serde_yaml::Value::String(key.into()));

    let mut restricted = false;
    match field("capture") {
        None | Some(serde_yaml::Value::Null) => {}
        Some(serde_yaml::Value::String(value)) if value.trim().eq_ignore_ascii_case("none") => {
            restricted = true;
        }
        Some(other) => return Err(format!("unrecognized capture value {other:?}")),
    }
    match field("sensitivity") {
        None => {}
        Some(serde_yaml::Value::String(value)) if value.trim().eq_ignore_ascii_case("normal") => {}
        Some(serde_yaml::Value::String(value))
            if value.trim().eq_ignore_ascii_case("restricted") =>
        {
            restricted = true;
        }
        Some(other) => return Err(format!("unrecognized sensitivity value {other:?}")),
    }
    Ok(if restricted {
        MeetingPrivacy::Restricted
    } else {
        MeetingPrivacy::Normal
    })
}

fn ensure_meeting_unrestricted(meeting: &Path) -> Result<(), ClipError> {
    let size = fs::metadata(meeting).map_err(io_err(meeting))?.len();
    if size > MAX_MEETING_BYTES {
        return Err(ClipError::PolicyUncertain {
            path: meeting.to_path_buf(),
            reason: "meeting file is too large to verify".into(),
        });
    }
    let bytes = fs::read(meeting).map_err(io_err(meeting))?;
    let content = String::from_utf8(bytes).map_err(|_| ClipError::PolicyUncertain {
        path: meeting.to_path_buf(),
        reason: "meeting file is not UTF-8".into(),
    })?;
    match meeting_privacy(&content) {
        Ok(MeetingPrivacy::Normal) => Ok(()),
        Ok(MeetingPrivacy::Restricted) => Err(ClipError::Restricted {
            path: meeting.to_path_buf(),
        }),
        Err(reason) => Err(ClipError::PolicyUncertain {
            path: meeting.to_path_buf(),
            reason,
        }),
    }
}

// ── Output ────────────────────────────────────────────────────────────────

/// Default directory for clip output: the active session's
/// `live/artifacts/` when a non-restricted session is live in `workspace`,
/// otherwise `<private_dir>/clips` (never a shared temp directory).
pub fn default_output_dir_in(workspace: &HarnessWorkspace, private_dir: &Path) -> PathBuf {
    let live_artifacts = workspace.live_dir().join(LIVE_ARTIFACTS_DIR);
    let live = workspace
        .read_session_meta()
        .is_some_and(|meta| meta.lifecycle == SessionLifecycle::Active);
    if live && !workspace.restricted_now() && live_artifacts.is_dir() {
        live_artifacts
    } else {
        private_dir.join("clips")
    }
}

/// [`default_output_dir_in`] for the default workspace of `config`.
pub fn default_output_dir(config: &Config) -> PathBuf {
    default_output_dir_in(
        &HarnessWorkspace::for_config(config),
        &Config::minutes_dir(),
    )
}

/// `clip-<stem>-<start>-<end>.wav` for a source and range.
pub fn default_file_name(source: &ClipSource, range: ClipRange) -> String {
    let stem = source
        .meeting
        .as_deref()
        .unwrap_or(&source.audio)
        .file_stem()
        .and_then(|stem| stem.to_str())
        .unwrap_or("audio");
    let stem: String = stem
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || matches!(c, '-' | '_') {
                c
            } else {
                '-'
            }
        })
        .take(80)
        .collect();
    let stamp = |ms: u64| format_ms(ms).replace([':', '.'], "");
    format!(
        "clip-{stem}-{}-{}.wav",
        stamp(range.start_ms),
        stamp(range.end_ms)
    )
}

/// What a clip write produced.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct ClipReport {
    /// WAV the clip was cut from.
    pub source: PathBuf,
    /// Saved meeting the audio belongs to, when known.
    pub meeting: Option<PathBuf>,
    /// Written clip.
    pub output: PathBuf,
    /// Requested range.
    pub requested: ClipRange,
    /// Actual start in milliseconds (frame-aligned).
    pub start_ms: u64,
    /// Actual end in milliseconds (frame-aligned; clamped to the audio end).
    pub end_ms: u64,
    /// True when the requested end ran past the audio and was clamped.
    pub clamped: bool,
    /// Sample rate of source and clip.
    pub sample_rate: u32,
    /// Channel count of source and clip.
    pub channels: u16,
    /// Frames (samples per channel) in the clip.
    pub frames: u64,
    /// Clip duration in milliseconds.
    pub duration_ms: u64,
}

static TMP_SEQ: AtomicU64 = AtomicU64::new(0);

/// Slice `range` out of the WAV at `source` into a new WAV at `out`
/// (same sample rate, channels, and sample format). `out` must end in
/// `.wav`, must not exist, and its parent directory must exist. A range
/// ending past the audio is clamped; one starting at or past the end errors.
pub fn slice_wav(source: &Path, range: ClipRange, out: &Path) -> Result<ClipReport, ClipError> {
    if !has_extension(source, &["wav", "wave"]) {
        return Err(ClipError::UnsupportedFormat {
            path: source.to_path_buf(),
        });
    }
    validate_output(out)?;

    let file = fs::File::open(source).map_err(io_err(source))?;
    let mut reader = hound::WavReader::new(BufReader::new(file)).map_err(wav_err(source))?;
    let spec = reader.spec();
    let sample_rate = u64::from(spec.sample_rate);
    if sample_rate == 0 || spec.channels == 0 {
        return Err(ClipError::Wav {
            path: source.to_path_buf(),
            message: "WAV header declares no samples".into(),
        });
    }
    let total_frames = u64::from(reader.duration());
    let duration_ms = total_frames * 1000 / sample_rate;
    let start_frame = range.start_ms * sample_rate / 1000;
    if start_frame >= total_frames {
        return Err(ClipError::RangeOutOfBounds {
            start_ms: range.start_ms,
            duration_ms,
        });
    }
    let requested_end_frame = range.end_ms.saturating_mul(sample_rate) / 1000;
    let clamped = requested_end_frame > total_frames;
    let end_frame = requested_end_frame.min(total_frames);
    let frames = end_frame - start_frame;
    let samples = frames * u64::from(spec.channels);
    // `start_frame < total_frames <= u32::MAX` (hound reports u32 frames).
    reader.seek(start_frame as u32).map_err(io_err(source))?;

    let tmp = temp_sibling(out);
    let written = (|| -> Result<(), ClipError> {
        let file = fs::File::create(&tmp).map_err(io_err(&tmp))?;
        let mut writer =
            hound::WavWriter::new(BufWriter::new(file), spec).map_err(wav_err(&tmp))?;
        let mut copied = 0u64;
        match spec.sample_format {
            hound::SampleFormat::Float => {
                for sample in reader.samples::<f32>().take(samples as usize) {
                    writer
                        .write_sample(sample.map_err(wav_err(source))?)
                        .map_err(wav_err(&tmp))?;
                    copied += 1;
                }
            }
            hound::SampleFormat::Int => {
                for sample in reader.samples::<i32>().take(samples as usize) {
                    writer
                        .write_sample(sample.map_err(wav_err(source))?)
                        .map_err(wav_err(&tmp))?;
                    copied += 1;
                }
            }
        }
        if copied != samples {
            return Err(ClipError::Wav {
                path: source.to_path_buf(),
                message: format!("audio ended early: read {copied} of {samples} samples"),
            });
        }
        writer.finalize().map_err(wav_err(&tmp))?;
        // Open with write access so `sync_all()` (`FlushFileBuffers`) succeeds on Windows.
        fs::OpenOptions::new()
            .write(true)
            .open(&tmp)
            .and_then(|file| file.sync_all())
            .map_err(io_err(&tmp))?;
        set_file_permissions_0600(&tmp);
        // Re-check right before publishing so a file that appeared meanwhile
        // is not replaced.
        if out.exists() {
            return Err(ClipError::Output {
                path: out.to_path_buf(),
                reason: "already exists; choose another --out path".into(),
            });
        }
        fs::rename(&tmp, out).map_err(io_err(out))
    })();
    if let Err(error) = written {
        let _ = fs::remove_file(&tmp);
        return Err(error);
    }

    Ok(ClipReport {
        source: source.to_path_buf(),
        meeting: None,
        output: out.to_path_buf(),
        requested: range,
        start_ms: start_frame * 1000 / sample_rate,
        end_ms: end_frame * 1000 / sample_rate,
        clamped,
        sample_rate: spec.sample_rate,
        channels: spec.channels,
        frames,
        duration_ms: frames * 1000 / sample_rate,
    })
}

fn validate_output(out: &Path) -> Result<(), ClipError> {
    let refuse = |reason: &str| ClipError::Output {
        path: out.to_path_buf(),
        reason: reason.into(),
    };
    if !has_extension(out, &["wav"]) {
        return Err(refuse("must end in .wav"));
    }
    if out.exists() || out.symlink_metadata().is_ok() {
        return Err(refuse("already exists; choose another --out path"));
    }
    let parent = out.parent().filter(|p| !p.as_os_str().is_empty());
    if let Some(parent) = parent {
        if !parent.is_dir() {
            return Err(refuse("parent directory does not exist"));
        }
    }
    Ok(())
}

fn temp_sibling(out: &Path) -> PathBuf {
    let name = out
        .file_name()
        .and_then(|name| name.to_str())
        .unwrap_or("clip.wav");
    out.with_file_name(format!(
        ".{name}.{}.{}.tmp",
        std::process::id(),
        TMP_SEQ.fetch_add(1, Ordering::Relaxed)
    ))
}

/// Resolve `target`, slice `range`, and write the clip to `out` (or a
/// default under [`default_output_dir`], created `0700` if needed).
pub fn clip(
    target: &str,
    range: ClipRange,
    out: Option<&Path>,
    config: &Config,
) -> Result<ClipReport, ClipError> {
    let source = resolve_source(target, config)?;
    let out = match out {
        Some(out) => out.to_path_buf(),
        None => {
            let dir = default_output_dir(config);
            create_private_dir(&dir)?;
            dir.join(default_file_name(&source, range))
        }
    };
    let mut report = slice_wav(&source.audio, range, &out)?;
    report.meeting = source.meeting;
    Ok(report)
}

fn create_private_dir(path: &Path) -> Result<(), ClipError> {
    if path.is_dir() {
        return Ok(());
    }
    fs::create_dir_all(path).map_err(io_err(path))?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let _ = fs::set_permissions(path, fs::Permissions::from_mode(0o700));
    }
    Ok(())
}

#[cfg(unix)]
fn set_file_permissions_0600(path: &Path) {
    use std::os::unix::fs::PermissionsExt;
    let _ = fs::set_permissions(path, fs::Permissions::from_mode(0o600));
}

#[cfg(not(unix))]
fn set_file_permissions_0600(_path: &Path) {}

#[cfg(test)]
mod tests {
    use super::*;

    fn write_wav(path: &Path, sample_rate: u32, channels: u16, frames: u32) {
        let spec = hound::WavSpec {
            channels,
            sample_rate,
            bits_per_sample: 16,
            sample_format: hound::SampleFormat::Int,
        };
        let mut writer = hound::WavWriter::create(path, spec).unwrap();
        for frame in 0..frames {
            for channel in 0..channels {
                // Distinct, recoverable value per (frame, channel).
                let value = ((frame % 16_000) as i32 * 2 + i32::from(channel)) as i16;
                writer.write_sample(value).unwrap();
            }
        }
        writer.finalize().unwrap();
    }

    fn config_for(dir: &Path) -> Config {
        Config {
            output_dir: dir.join("meetings"),
            ..Config::default()
        }
    }

    #[test]
    fn parses_seconds_minutes_and_hours() {
        assert_eq!(parse_timestamp("85").unwrap(), 85_000);
        assert_eq!(parse_timestamp("85.5").unwrap(), 85_500);
        assert_eq!(parse_timestamp(".25").unwrap(), 250);
        assert_eq!(parse_timestamp("1.0006").unwrap(), 1_001);
        assert_eq!(parse_timestamp("01:25").unwrap(), 85_000);
        assert_eq!(parse_timestamp("90:00").unwrap(), 5_400_000);
        assert_eq!(parse_timestamp("1:02:03.5").unwrap(), 3_723_500);
        assert_eq!(parse_timestamp(" 00:01:25 ").unwrap(), 85_000);

        assert_eq!(
            ClipRange::parse("01:25-01:45").unwrap(),
            ClipRange {
                start_ms: 85_000,
                end_ms: 105_000
            }
        );
        assert_eq!(
            ClipRange::parse("00:01:25-00:01:45").unwrap(),
            ClipRange::parse("85-105").unwrap()
        );
        assert_eq!(ClipRange::parse("85-105").unwrap().duration_ms(), 20_000);
    }

    #[test]
    fn rejects_invalid_and_inverted_ranges() {
        for bad in [
            "", "abc", "1:2:3:4", "01:60", "1:60:00", "-5", "1e3", "+5", "1..2", "::", "1:",
        ] {
            assert!(parse_timestamp(bad).is_err(), "{bad:?} parsed");
        }
        for bad in ["85", "105-85", "85-85", "01:45-01:25", "x-10", "10-"] {
            assert!(
                matches!(ClipRange::parse(bad), Err(ClipError::InvalidRange(_))),
                "{bad:?} parsed"
            );
        }
        assert_eq!(
            ClipRange::from_parts(None, Some("1:00"), Some("1:30")).unwrap(),
            ClipRange::new(60_000, 90_000).unwrap()
        );
        assert!(ClipRange::from_parts(Some("1-2"), Some("1"), None).is_err());
        assert!(ClipRange::from_parts(None, Some("1"), None).is_err());
        assert!(ClipRange::from_parts(None, None, None).is_err());
    }

    #[test]
    fn slices_exact_frames_and_samples_from_a_synthetic_wav() {
        let dir = tempfile::tempdir().unwrap();
        let source = dir.path().join("meeting.wav");
        // 3 s of 16 kHz stereo.
        write_wav(&source, 16_000, 2, 48_000);
        let out = dir.path().join("clip.wav");
        let report = slice_wav(&source, ClipRange::parse("1-2.5").unwrap(), &out).unwrap();

        assert_eq!(report.frames, 24_000);
        assert_eq!(report.start_ms, 1_000);
        assert_eq!(report.end_ms, 2_500);
        assert_eq!(report.duration_ms, 1_500);
        assert!(!report.clamped);

        let mut reader = hound::WavReader::open(&out).unwrap();
        let spec = reader.spec();
        assert_eq!(spec.sample_rate, 16_000);
        assert_eq!(spec.channels, 2);
        assert_eq!(spec.bits_per_sample, 16);
        assert_eq!(reader.duration(), 24_000);
        let samples: Vec<i16> = reader.samples::<i16>().map(Result::unwrap).collect();
        assert_eq!(samples.len(), 48_000);
        // First clip frame is source frame 16_000 (value wraps at 16_000).
        assert_eq!(&samples[..4], &[0, 1, 2, 3]);
        let last_frame = 16_000 + 24_000 - 1;
        let expected_last = ((last_frame % 16_000) * 2) as i16;
        assert_eq!(samples[samples.len() - 2], expected_last);
        assert_eq!(samples[samples.len() - 1], expected_last + 1);

        // No temp files left behind.
        let names: Vec<_> = fs::read_dir(dir.path())
            .unwrap()
            .map(|e| e.unwrap().file_name().into_string().unwrap())
            .collect();
        assert!(names.iter().all(|n| !n.ends_with(".tmp")), "{names:?}");
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            assert_eq!(
                fs::metadata(&out).unwrap().permissions().mode() & 0o777,
                0o600
            );
        }
    }

    #[test]
    fn float_wavs_round_trip_and_ends_clamp_to_the_audio() {
        let dir = tempfile::tempdir().unwrap();
        let source = dir.path().join("float.wav");
        let spec = hound::WavSpec {
            channels: 1,
            sample_rate: 8_000,
            bits_per_sample: 32,
            sample_format: hound::SampleFormat::Float,
        };
        let mut writer = hound::WavWriter::create(&source, spec).unwrap();
        for i in 0..16_000 {
            writer.write_sample(i as f32 / 16_000.0).unwrap();
        }
        writer.finalize().unwrap();

        let out = dir.path().join("tail.wav");
        let report = slice_wav(&source, ClipRange::parse("1.5-10").unwrap(), &out).unwrap();
        assert!(report.clamped);
        assert_eq!(report.end_ms, 2_000);
        assert_eq!(report.frames, 4_000);
        let mut reader = hound::WavReader::open(&out).unwrap();
        assert_eq!(reader.spec().sample_format, hound::SampleFormat::Float);
        let samples: Vec<f32> = reader.samples::<f32>().map(Result::unwrap).collect();
        assert_eq!(samples.len(), 4_000);
        assert_eq!(samples[0], 12_000.0 / 16_000.0);

        assert!(matches!(
            slice_wav(
                &source,
                ClipRange::parse("2-3").unwrap(),
                &dir.path().join("x.wav")
            ),
            Err(ClipError::RangeOutOfBounds {
                start_ms: 2_000,
                duration_ms: 2_000
            })
        ));
    }

    #[test]
    fn output_is_never_overwritten_and_must_be_wav() {
        let dir = tempfile::tempdir().unwrap();
        let source = dir.path().join("a.wav");
        write_wav(&source, 8_000, 1, 8_000);
        let range = ClipRange::parse("0-0.5").unwrap();
        let existing = dir.path().join("exists.wav");
        fs::write(&existing, b"keep me").unwrap();
        assert!(matches!(
            slice_wav(&source, range, &existing),
            Err(ClipError::Output { .. })
        ));
        assert_eq!(fs::read(&existing).unwrap(), b"keep me");
        // Overwriting the source itself is refused the same way.
        assert!(slice_wav(&source, range, &source).is_err());
        assert!(slice_wav(&source, range, &dir.path().join("clip.mp3")).is_err());
        assert!(slice_wav(&source, range, &dir.path().join("missing/clip.wav")).is_err());
        assert!(matches!(
            slice_wav(&dir.path().join("a.m4a"), range, &dir.path().join("c.wav")),
            Err(ClipError::UnsupportedFormat { .. })
        ));
    }

    #[test]
    fn meeting_privacy_fails_closed() {
        let normal = "---\ntitle: A\nsensitivity: normal\n---\nbody";
        assert_eq!(meeting_privacy(normal).unwrap(), MeetingPrivacy::Normal);
        assert_eq!(
            meeting_privacy("no frontmatter").unwrap(),
            MeetingPrivacy::Normal
        );
        for restricted in [
            "---\ntitle: A\nsensitivity: restricted\n---\n",
            "---\ntitle: A\ncapture: none\n---\n",
            "---\ntitle: A\nsensitivity: Restricted\ncapture: none\n---\n",
        ] {
            assert_eq!(
                meeting_privacy(restricted).unwrap(),
                MeetingPrivacy::Restricted
            );
        }
        for uncertain in [
            "---\nsensitivity:\n---\n",
            "---\nsensitivity: secret\n---\n",
            "---\ncapture: partial\n---\n",
            "---\n: : bad [yaml\n---\n",
        ] {
            assert!(meeting_privacy(uncertain).is_err(), "{uncertain:?}");
        }
    }

    #[test]
    fn resolves_meetings_and_refuses_restricted_or_missing_audio() {
        let dir = tempfile::tempdir().unwrap();
        let config = config_for(dir.path());
        let restricted_dir = dir.path().join("restricted");
        fs::create_dir_all(&config.output_dir).unwrap();
        fs::create_dir_all(&restricted_dir).unwrap();

        // Normal meeting with retained WAV: by path and by slug.
        let md = config.output_dir.join("2026-12-01-pricing-sync.md");
        fs::write(&md, "---\ntitle: Pricing sync\n---\nTranscript\n").unwrap();
        write_wav(&md.with_extension("wav"), 8_000, 1, 8_000);
        let by_path = resolve_source_in(md.to_str().unwrap(), &config, &restricted_dir).unwrap();
        assert_eq!(by_path.audio, md.with_extension("wav"));
        assert_eq!(by_path.meeting.as_deref(), Some(md.as_path()));
        let by_slug = resolve_source_in("pricing-sync", &config, &restricted_dir).unwrap();
        assert_eq!(
            by_slug.audio.canonicalize().unwrap(),
            md.with_extension("wav").canonicalize().unwrap()
        );

        // Restricted meeting: refused by path, by slug, and via its WAV.
        let restricted_meeting = config.output_dir.join("2026-12-02-board.md");
        fs::write(
            &restricted_meeting,
            "---\ntitle: Board\nsensitivity: restricted\n---\nx\n",
        )
        .unwrap();
        write_wav(&restricted_meeting.with_extension("wav"), 8_000, 1, 8_000);
        for target in [
            restricted_meeting.to_str().unwrap().to_string(),
            "board".to_string(),
            restricted_meeting
                .with_extension("wav")
                .to_str()
                .unwrap()
                .to_string(),
        ] {
            assert!(
                matches!(
                    resolve_source_in(&target, &config, &restricted_dir),
                    Err(ClipError::Restricted { .. })
                ),
                "restricted target was not refused"
            );
        }
        let no_capture = config.output_dir.join("2026-12-03-hr.md");
        fs::write(&no_capture, "---\ntitle: HR\ncapture: none\n---\n").unwrap();
        assert!(matches!(
            resolve_source_in(no_capture.to_str().unwrap(), &config, &restricted_dir),
            Err(ClipError::Restricted { .. })
        ));

        // Audio stored under the restricted data directory is refused.
        let private_wav = restricted_dir.join("capture.wav");
        write_wav(&private_wav, 8_000, 1, 800);
        assert!(matches!(
            resolve_source_in(private_wav.to_str().unwrap(), &config, &restricted_dir),
            Err(ClipError::Restricted { .. })
        ));

        // Pruned audio: honest, actionable message.
        let pruned = config.output_dir.join("2026-11-01-retro.md");
        fs::write(&pruned, "---\ntitle: Retro\n---\n").unwrap();
        let error =
            resolve_source_in(pruned.to_str().unwrap(), &config, &restricted_dir).unwrap_err();
        assert!(matches!(error, ClipError::MissingAudio { .. }));
        let message = error.to_string();
        assert!(message.contains("no longer on disk"), "{message}");
        assert!(message.contains("retention"), "{message}");
        assert!(message.contains("retro.wav"), "{message}");

        // A native call capture keeps a MOV container: reported, not decoded.
        let call = config.output_dir.join("2026-11-02-call.md");
        fs::write(&call, "---\ntitle: Call\n---\n").unwrap();
        fs::write(call.with_extension("mov"), b"not decoded").unwrap();
        assert!(matches!(
            resolve_source_in(call.to_str().unwrap(), &config, &restricted_dir),
            Err(ClipError::UnsupportedFormat { .. })
        ));

        assert!(matches!(
            resolve_source_in("no-such-meeting", &config, &restricted_dir),
            Err(ClipError::NotFound(_))
        ));
    }

    #[test]
    fn default_output_prefers_live_artifacts_only_during_an_active_session() {
        fn never() -> bool {
            false
        }
        fn always() -> bool {
            true
        }
        let dir = tempfile::tempdir().unwrap();
        let private = dir.path().join("private");
        let workspace = HarnessWorkspace::new(
            dir.path().join("workspace"),
            dir.path().join("meetings"),
            private.clone(),
        )
        .with_restriction_probe(never);
        assert_eq!(
            default_output_dir_in(&workspace, &private),
            private.join("clips")
        );
        let _session = workspace
            .begin_session(crate::workspace::SessionStart::new(
                crate::pid::CaptureMode::Meeting,
            ))
            .unwrap();
        assert_eq!(
            default_output_dir_in(&workspace, &private),
            workspace.live_dir().join("artifacts")
        );
        let restricted = workspace.clone().with_restriction_probe(always);
        assert_eq!(
            default_output_dir_in(&restricted, &private),
            private.join("clips")
        );

        let source = ClipSource {
            audio: dir.path().join("x.wav"),
            meeting: Some(dir.path().join("2026-12-01 pricing/sync.md")),
        };
        assert_eq!(
            default_file_name(&source, ClipRange::parse("85-105.5").unwrap()),
            "clip-sync-000125-000145500.wav"
        );
    }
}
