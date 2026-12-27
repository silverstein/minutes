use crate::config::Config;
use crate::jobs::{JobState, ProcessingJob};
use crate::markdown::{split_frontmatter, Frontmatter, OutputStatus, Sensitivity};
use chrono::{DateTime, Local};
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, HashMap, HashSet};
use std::fs;
use std::path::{Path, PathBuf};

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum RetentionAudioClass {
    Successful,
    FailedOrNeedsReview,
    /// Audio belonging to a `sensitivity: restricted` meeting. Held on the
    /// tighter `restricted_audio_days` window regardless of success/failure.
    Restricted,
    RuntimeScratch,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum RetentionAction {
    Keep,
    DeleteCandidate,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RetentionAudioItem {
    pub path: PathBuf,
    pub bytes: u64,
    pub class: RetentionAudioClass,
    pub action: RetentionAction,
    pub reason: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub markdown_path: Option<PathBuf>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub age_days: Option<i64>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, Default)]
pub struct RetentionTotals {
    pub raw_audio_bytes: u64,
    pub delete_candidate_bytes: u64,
    pub raw_audio_files: usize,
    pub delete_candidate_files: usize,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RetentionPlan {
    pub generated_at: DateTime<Local>,
    pub output_dir: PathBuf,
    pub items: Vec<RetentionAudioItem>,
    pub totals: RetentionTotals,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RetentionRemovalError {
    pub path: PathBuf,
    pub error: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, Default)]
pub struct RetentionRemoval {
    pub removed: Vec<PathBuf>,
    pub errors: Vec<RetentionRemovalError>,
}

/// Delete every `DeleteCandidate` in `plan`. Markdown and kept audio are never
/// touched; this is the one destructive step shared by `minutes cleanup
/// --apply` and the desktop startup runner.
///
/// Safety guards re-checked at apply time:
/// - Symlinks are never unlinked or followed.
/// - Scratch / job audio under `~/.minutes/native-captures` or `~/.minutes/jobs`
///   is refused if a recording or processing worker is currently active, or if
///   an active (non-terminal) job now references the file or its stem group.
pub fn apply_audio_retention(plan: &RetentionPlan) -> RetentionRemoval {
    let mut removal = RetentionRemoval::default();
    let minutes_dir = Config::minutes_dir();
    let native_captures_dir = minutes_dir.join("native-captures");
    let jobs_dir = minutes_dir.join("jobs");
    let active_recording = any_recording_active();
    let active_worker = crate::jobs::worker_active();
    let active_job_keys = active_job_group_keys(&crate::jobs::snapshot_all_jobs_readonly());

    for item in plan
        .items
        .iter()
        .filter(|item| item.action == RetentionAction::DeleteCandidate)
    {
        match fs::symlink_metadata(&item.path) {
            Ok(meta) if meta.file_type().is_symlink() => {
                removal.errors.push(RetentionRemovalError {
                    path: item.path.clone(),
                    error: "refusing to delete symlink".into(),
                });
                continue;
            }
            Ok(meta) if !meta.file_type().is_file() => {
                removal.errors.push(RetentionRemovalError {
                    path: item.path.clone(),
                    error: "refusing to delete non-regular file".into(),
                });
                continue;
            }
            Ok(_) => {}
            Err(error) => {
                removal.errors.push(RetentionRemovalError {
                    path: item.path.clone(),
                    error: error.to_string(),
                });
                continue;
            }
        }

        let in_runtime_dir =
            item.path.starts_with(&native_captures_dir) || item.path.starts_with(&jobs_dir);
        if in_runtime_dir || item.class == RetentionAudioClass::RuntimeScratch {
            if active_recording {
                removal.errors.push(RetentionRemovalError {
                    path: item.path.clone(),
                    error: "skipped scratch deletion while recording is active".into(),
                });
                continue;
            }
            if active_worker {
                removal.errors.push(RetentionRemovalError {
                    path: item.path.clone(),
                    error: "skipped scratch deletion while processing worker is active".into(),
                });
                continue;
            }
            if active_job_keys.contains(&stem_group_key(&item.path)) {
                removal.errors.push(RetentionRemovalError {
                    path: item.path.clone(),
                    error: "skipped scratch deletion referenced by active processing job".into(),
                });
                continue;
            }
        }

        match fs::remove_file(&item.path) {
            Ok(()) => removal.removed.push(item.path.clone()),
            Err(error) => removal.errors.push(RetentionRemovalError {
                path: item.path.clone(),
                error: error.to_string(),
            }),
        }
    }
    removal
}

/// Give completed jobs whose audio never reached the saved meeting another
/// chance to move it there. Returns how many recordings were moved.
///
/// Run this before planning a cleanup that will be applied. Audio that arrives
/// is ordinary meeting audio from then on, so the meeting's own retention
/// applies to it, including the shorter window for restricted meetings. Audio
/// that still cannot be moved stays protected as the only copy.
///
/// This moves files, so a preview must not call it.
pub fn retry_failed_audio_handoffs(config: &Config) -> usize {
    let jobs = crate::jobs::snapshot_all_jobs_readonly();
    // Checked after the snapshot: a worker marks its job complete before moving
    // the audio, so with no worker left, no completed job is still mid-move.
    if any_recording_active() || crate::jobs::worker_active() {
        return 0;
    }
    // Two cleanups (the app at startup, the CLI) must not move the same files.
    let Some(_lock) = lock_audio_handoffs() else {
        return 0;
    };
    let scratch_roots = scratch_roots(config);
    let jobs_by_group = index_jobs_by_group(&jobs);
    jobs.iter()
        .filter(|job| job.state == JobState::Complete)
        .filter(|job| {
            // Only Minutes' own scratch, never audio already in the library.
            let audio = Path::new(&job.audio_path);
            scratch_roots.iter().any(|(_, root)| audio.starts_with(root))
                // Another job that still needs these files has the first claim.
                && job_group_keys(audio).iter().all(|key| {
                    jobs_by_group.get(key).is_some_and(|owner| owner.id == job.id)
                })
        })
        .filter(|job| verified_durable_output_markdown(job).is_some())
        .filter(|job| crate::jobs::retry_audio_handoff(job, config))
        .count()
}

/// Held for as long as the returned file is open. `None` when another process
/// has it, or when there is no jobs directory and so nothing to move.
fn lock_audio_handoffs() -> Option<fs::File> {
    let mut options = fs::OpenOptions::new();
    options.create(true).truncate(false).write(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.mode(0o600);
    }
    let file = options
        .open(
            Config::minutes_dir()
                .join("jobs")
                .join("audio-handoff.lock"),
        )
        .ok()?;
    fs2::FileExt::try_lock_exclusive(&file).ok()?;
    Some(file)
}

pub fn preview_audio_retention(config: &Config, now: DateTime<Local>) -> RetentionPlan {
    let mut items = Vec::new();
    let mut seen_audio = HashSet::new();

    collect_library_audio(config, now, &mut seen_audio, &mut items);
    collect_runtime_scratch(config, now, &seen_audio, &mut items);

    let totals = totals_for(&items);
    RetentionPlan {
        generated_at: now,
        output_dir: config.output_dir.clone(),
        items,
        totals,
    }
}

fn collect_library_audio(
    config: &Config,
    now: DateTime<Local>,
    seen_audio: &mut HashSet<PathBuf>,
    items: &mut Vec<RetentionAudioItem>,
) {
    for entry in walkdir::WalkDir::new(&config.output_dir)
        .into_iter()
        .flatten()
        .filter(|entry| entry.file_type().is_file())
    {
        let md_path = entry.path();
        if md_path.extension().and_then(|ext| ext.to_str()) != Some("md") {
            continue;
        }
        let Ok(content) = fs::read_to_string(md_path) else {
            continue;
        };
        let (frontmatter_str, _) = split_frontmatter(&content);
        let Ok(frontmatter) = serde_yaml::from_str::<Frontmatter>(frontmatter_str) else {
            continue;
        };

        let pinned = config.retention.keep_pinned_audio && audio_is_pinned(frontmatter_str);
        // Sensitivity takes precedence over success/failure: a restricted
        // meeting's audio is held on the tight window even if transcription
        // succeeded. Explicit pinning still wins below (operator intent).
        let class = if matches!(frontmatter.sensitivity, Some(Sensitivity::Restricted)) {
            RetentionAudioClass::Restricted
        } else if frontmatter.status == Some(OutputStatus::NoSpeech) {
            RetentionAudioClass::FailedOrNeedsReview
        } else {
            RetentionAudioClass::Successful
        };
        let age_days = now
            .signed_duration_since(frontmatter.date)
            .num_days()
            .max(0);
        let retention_days = match class {
            RetentionAudioClass::Successful => config.retention.successful_audio_days,
            RetentionAudioClass::FailedOrNeedsReview => config.retention.failed_audio_days,
            RetentionAudioClass::Restricted => config.retention.restricted_audio_days,
            RetentionAudioClass::RuntimeScratch => 0,
        } as i64;

        let (action, reason) = library_action_and_reason(pinned, age_days, retention_days, &class);

        for path in library_audio_paths(md_path) {
            let Ok(metadata) = fs::metadata(&path) else {
                continue;
            };
            seen_audio.insert(path.clone());
            items.push(RetentionAudioItem {
                path,
                bytes: metadata.len(),
                class: class.clone(),
                action: action.clone(),
                reason: reason.clone(),
                markdown_path: Some(md_path.to_path_buf()),
                age_days: Some(age_days),
            });
        }
    }
}

fn library_audio_paths(markdown_path: &Path) -> Vec<PathBuf> {
    crate::capture::meeting_audio_artifact_paths(markdown_path)
        .into_iter()
        .filter(|path| is_audio_path(path))
        .collect()
}

fn library_action_and_reason(
    pinned: bool,
    age_days: i64,
    retention_days: i64,
    class: &RetentionAudioClass,
) -> (RetentionAction, String) {
    if pinned {
        return (
            RetentionAction::Keep,
            "audio retention pinned in frontmatter".into(),
        );
    }
    if age_days <= retention_days {
        return (
            RetentionAction::Keep,
            format!("within {} day retention window", retention_days),
        );
    }

    let reason = match class {
        RetentionAudioClass::Successful => {
            format!(
                "successful recording audio older than {} days",
                retention_days
            )
        }
        RetentionAudioClass::FailedOrNeedsReview => {
            format!(
                "failed/needs-review audio older than {} days",
                retention_days
            )
        }
        RetentionAudioClass::Restricted => {
            format!(
                "restricted (sensitive) audio older than {} days",
                retention_days
            )
        }
        RetentionAudioClass::RuntimeScratch => "runtime scratch audio".into(),
    };
    (RetentionAction::DeleteCandidate, reason)
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ScratchRootKind {
    NativeCaptures,
    Jobs,
    FailedCaptures,
}

#[derive(Debug)]
struct DiscoveredAudioFile {
    path: PathBuf,
    bytes: u64,
    modified: Option<DateTime<Local>>,
}

/// Group native-call stem siblings (`<base>.mov`, `<base>.voice.wav`,
/// `<base>.system.wav`) under one shared key in the same parent directory so
/// MOV + voice + system stems are always evaluated and retired as one atomic
/// group. Plain audio files map to their own path.
fn stem_group_key(path: &Path) -> PathBuf {
    let Some(parent) = path.parent() else {
        return path.to_path_buf();
    };
    let Some(name) = path.file_name().and_then(|n| n.to_str()) else {
        return path.to_path_buf();
    };
    for suffix in [".voice.wav", ".system.wav", ".mov"] {
        if let Some(base) = name.strip_suffix(suffix) {
            if !base.is_empty() {
                return parent.join(format!("{base}.__native_group__"));
            }
        }
    }
    path.to_path_buf()
}

/// Every scratch group a job's audio belongs to. A mixed recording `<base>.wav`
/// can have `<base>.voice.wav` and `<base>.system.wav` beside it, and those form
/// their own stem group, so the job has to claim both.
fn job_group_keys(audio_path: &Path) -> Vec<PathBuf> {
    let key = stem_group_key(audio_path);
    let mut keys = vec![key.clone()];
    if key == audio_path {
        if let Some(stems) = crate::capture::stem_paths_for(audio_path) {
            keys.push(stem_group_key(&stems.voice));
        }
    }
    keys
}

fn any_recording_active() -> bool {
    crate::pid::pid_file_is_active(&crate::pid::pid_path())
        || crate::pid::pid_file_is_active(&crate::pid::live_transcript_pid_path())
        || crate::pid::pid_file_is_active(&crate::pid::dictation_pid_path())
}

fn active_job_group_keys(jobs: &[ProcessingJob]) -> HashSet<PathBuf> {
    jobs.iter()
        .filter(|job| !job.state.is_terminal())
        .flat_map(|job| job_group_keys(Path::new(&job.audio_path)))
        .collect()
}

fn job_state_priority(state: JobState) -> u8 {
    // Active jobs win over failed/needs-review, which win over completed jobs,
    // so a retried or still-referenced stem group is never downgraded to
    // delete-candidate by an older completed record.
    if !state.is_terminal() {
        3
    } else if matches!(state, JobState::Failed | JobState::NeedsReview) {
        2
    } else {
        1
    }
}

fn index_jobs_by_group(jobs: &[ProcessingJob]) -> HashMap<PathBuf, &ProcessingJob> {
    let mut map: HashMap<PathBuf, &ProcessingJob> = HashMap::new();
    for job in jobs {
        for key in job_group_keys(Path::new(&job.audio_path)) {
            let replace = match map.get(&key) {
                None => true,
                Some(existing) => {
                    let new_prio = job_state_priority(job.state);
                    let old_prio = job_state_priority(existing.state);
                    new_prio > old_prio
                        || (new_prio == old_prio
                            && job.finished_at.unwrap_or(job.created_at)
                                > existing.finished_at.unwrap_or(existing.created_at))
                }
            };
            if replace {
                map.insert(key, job);
            }
        }
    }
    map
}

/// Whether `scratch` was also placed beside the saved meeting, whole.
///
/// The Markdown is saved before the audio moves, so a finished job on its own
/// proves nothing about the audio: the move can fail, or the app can die first.
fn has_preserved_copy(scratch: &DiscoveredAudioFile, output_md: &Path) -> bool {
    let Some(name) = scratch.path.file_name().and_then(|name| name.to_str()) else {
        return false;
    };
    let extension = [".voice.wav", ".system.wav"]
        .into_iter()
        .find(|suffix| name.ends_with(suffix))
        .map(|suffix| &suffix[1..])
        .or_else(|| scratch.path.extension().and_then(|ext| ext.to_str()));
    let Some(extension) = extension else {
        return false;
    };
    fs::symlink_metadata(output_md.with_extension(extension))
        .is_ok_and(|meta| meta.file_type().is_file() && meta.len() == scratch.bytes)
}

fn verified_durable_output_markdown(job: &ProcessingJob) -> Option<PathBuf> {
    let raw = job.output_path.as_deref()?;
    let path = PathBuf::from(raw);
    let meta = fs::symlink_metadata(&path).ok()?;
    if meta.file_type().is_file() && meta.len() > 0 {
        Some(path)
    } else {
        None
    }
}

fn scratch_roots(config: &Config) -> [(ScratchRootKind, PathBuf); 3] {
    [
        (
            ScratchRootKind::NativeCaptures,
            Config::minutes_dir().join("native-captures"),
        ),
        (ScratchRootKind::Jobs, Config::minutes_dir().join("jobs")),
        (
            ScratchRootKind::FailedCaptures,
            config.output_dir.join("failed-captures"),
        ),
    ]
}

fn collect_runtime_scratch(
    config: &Config,
    now: DateTime<Local>,
    seen_audio: &HashSet<PathBuf>,
    items: &mut Vec<RetentionAudioItem>,
) {
    let jobs = crate::jobs::snapshot_all_jobs_readonly();
    let jobs_by_group = index_jobs_by_group(&jobs);
    let active_recording = any_recording_active();
    let active_worker = crate::jobs::worker_active();
    let failed_window_days = config.retention.failed_audio_days as i64;

    for (kind, root) in scratch_roots(config) {
        if !root.is_dir() {
            continue;
        }
        let mut groups: BTreeMap<PathBuf, Vec<DiscoveredAudioFile>> = BTreeMap::new();
        for entry in walkdir::WalkDir::new(&root)
            .max_depth(2)
            .follow_links(false)
            .into_iter()
            .flatten()
        {
            // Never follow or inventory symlinks in scratch/recovery dirs.
            if entry.path_is_symlink() || !entry.file_type().is_file() {
                continue;
            }
            let path = entry.path().to_path_buf();
            if !is_audio_path(&path) || seen_audio.contains(&path) {
                continue;
            }
            let Ok(metadata) = fs::symlink_metadata(&path) else {
                continue;
            };
            if !metadata.file_type().is_file() {
                continue;
            }
            let modified = metadata.modified().ok().map(DateTime::<Local>::from);
            let group_key = stem_group_key(&path);
            groups
                .entry(group_key)
                .or_default()
                .push(DiscoveredAudioFile {
                    path,
                    bytes: metadata.len(),
                    modified,
                });
        }

        for (group_key, mut files) in groups {
            files.sort_by(|a, b| a.path.cmp(&b.path));

            // Use the newest mtime across all siblings in the stem group so a
            // partial or recently updated native capture group is never split.
            let newest_mtime = files.iter().filter_map(|f| f.modified).max();
            let group_age_days =
                newest_mtime.map(|ts| now.signed_duration_since(ts).num_days().max(0));

            let matched_job = jobs_by_group.get(&group_key).copied();
            let (class, action, reason, markdown_path, age_days) = classify_scratch_group(
                kind,
                &files,
                matched_job,
                active_recording,
                active_worker,
                now,
                group_age_days,
                failed_window_days,
            );

            for file in files {
                items.push(RetentionAudioItem {
                    path: file.path,
                    bytes: file.bytes,
                    class: class.clone(),
                    action: action.clone(),
                    reason: reason.clone(),
                    markdown_path: markdown_path.clone(),
                    age_days,
                });
            }
        }
    }
}

#[allow(clippy::too_many_arguments)]
fn classify_scratch_group(
    kind: ScratchRootKind,
    files: &[DiscoveredAudioFile],
    matched_job: Option<&ProcessingJob>,
    active_recording: bool,
    active_worker: bool,
    now: DateTime<Local>,
    group_age_days: Option<i64>,
    failed_window_days: i64,
) -> (
    RetentionAudioClass,
    RetentionAction,
    String,
    Option<PathBuf>,
    Option<i64>,
) {
    // Hard Conversation-Trust barriers: never mark runtime scratch for deletion
    // while recording or background processing is active, or while an active
    // non-terminal job owns the group.
    if matches!(
        kind,
        ScratchRootKind::NativeCaptures | ScratchRootKind::Jobs
    ) {
        if active_recording {
            return (
                RetentionAudioClass::RuntimeScratch,
                RetentionAction::Keep,
                "recording in progress; runtime scratch excluded from cleanup".into(),
                None,
                group_age_days,
            );
        }
        if active_worker {
            return (
                RetentionAudioClass::RuntimeScratch,
                RetentionAction::Keep,
                "processing worker active; runtime scratch excluded from cleanup".into(),
                None,
                group_age_days,
            );
        }
    }

    if let Some(job) = matched_job {
        if !job.state.is_terminal() {
            return (
                RetentionAudioClass::RuntimeScratch,
                RetentionAction::Keep,
                "referenced by active processing job".into(),
                None,
                group_age_days,
            );
        }

        if matches!(job.state, JobState::Failed | JobState::NeedsReview) {
            let job_ts = job.finished_at.unwrap_or(job.created_at);
            let age_days = now.signed_duration_since(job_ts).num_days().max(0);
            if age_days <= failed_window_days {
                return (
                    RetentionAudioClass::FailedOrNeedsReview,
                    RetentionAction::Keep,
                    format!(
                        "failed/needs-review job audio within {} day retention window",
                        failed_window_days
                    ),
                    None,
                    Some(age_days),
                );
            }
            return (
                RetentionAudioClass::FailedOrNeedsReview,
                RetentionAction::DeleteCandidate,
                format!(
                    "failed/needs-review job audio older than {} days",
                    failed_window_days
                ),
                None,
                Some(age_days),
            );
        }

        if job.state == JobState::Complete {
            // Explicit durable ownership handoff check: only mark completed-job
            // scratch for deletion when the saved meeting Markdown exists and is
            // non-empty on disk, and every file of the group was preserved beside
            // it. Otherwise retain to prevent last-copy loss.
            if let Some(output_md) = verified_durable_output_markdown(job) {
                if !files
                    .iter()
                    .all(|file| has_preserved_copy(file, &output_md))
                {
                    return (
                        RetentionAudioClass::RuntimeScratch,
                        RetentionAction::Keep,
                        "only copy; the next applied cleanup retries moving it beside the saved meeting"
                            .into(),
                        Some(output_md),
                        group_age_days,
                    );
                }
                let job_ts = job.finished_at.unwrap_or(job.created_at);
                let age_days = now.signed_duration_since(job_ts).num_days().max(0);
                return (
                    RetentionAudioClass::RuntimeScratch,
                    RetentionAction::DeleteCandidate,
                    "completed job scratch audio superseded by saved meeting".into(),
                    Some(output_md),
                    Some(age_days),
                );
            }
            return (
                RetentionAudioClass::RuntimeScratch,
                RetentionAction::Keep,
                "completed job output missing; retaining scratch audio".into(),
                None,
                group_age_days,
            );
        }
    }

    // No job references this group.
    match kind {
        ScratchRootKind::FailedCaptures => {
            if active_recording || active_worker {
                return (
                    RetentionAudioClass::FailedOrNeedsReview,
                    RetentionAction::Keep,
                    "active recording or processing worker; recovery audio kept".into(),
                    None,
                    group_age_days,
                );
            }
            match group_age_days {
                Some(age) if age > failed_window_days => (
                    RetentionAudioClass::FailedOrNeedsReview,
                    RetentionAction::DeleteCandidate,
                    format!(
                        "failed-capture recovery audio older than {} days",
                        failed_window_days
                    ),
                    None,
                    Some(age),
                ),
                age => (
                    RetentionAudioClass::FailedOrNeedsReview,
                    RetentionAction::Keep,
                    format!(
                        "failed-capture recovery audio within {} day retention window",
                        failed_window_days
                    ),
                    None,
                    age,
                ),
            }
        }
        ScratchRootKind::NativeCaptures | ScratchRootKind::Jobs => {
            let label = match kind {
                ScratchRootKind::NativeCaptures => "orphan native-capture scratch",
                ScratchRootKind::Jobs => "orphan job scratch",
                ScratchRootKind::FailedCaptures => unreachable!(),
            };
            match group_age_days {
                Some(age) if age > failed_window_days => (
                    RetentionAudioClass::RuntimeScratch,
                    RetentionAction::DeleteCandidate,
                    format!("{label} older than {} days", failed_window_days),
                    None,
                    Some(age),
                ),
                age => (
                    RetentionAudioClass::RuntimeScratch,
                    RetentionAction::Keep,
                    format!("{label} within {} day retention window", failed_window_days),
                    None,
                    age,
                ),
            }
        }
    }
}

fn totals_for(items: &[RetentionAudioItem]) -> RetentionTotals {
    let mut totals = RetentionTotals::default();
    for item in items {
        totals.raw_audio_bytes += item.bytes;
        totals.raw_audio_files += 1;
        if item.action == RetentionAction::DeleteCandidate {
            totals.delete_candidate_bytes += item.bytes;
            totals.delete_candidate_files += 1;
        }
    }
    totals
}

fn is_audio_path(path: &Path) -> bool {
    matches!(
        path.extension()
            .and_then(|ext| ext.to_str())
            .map(|ext| ext.to_ascii_lowercase()),
        Some(ext) if matches!(ext.as_str(), "wav" | "m4a" | "mp3" | "ogg" | "webm" | "mov")
    )
}

fn audio_is_pinned(frontmatter: &str) -> bool {
    let Ok(value) = serde_yaml::from_str::<serde_yaml::Value>(frontmatter) else {
        return false;
    };
    yaml_string_field(&value, "audio_retention")
        .is_some_and(|value| value.eq_ignore_ascii_case("pinned"))
        || yaml_bool_field(&value, "keep_audio").unwrap_or(false)
}

fn yaml_string_field<'a>(value: &'a serde_yaml::Value, key: &str) -> Option<&'a str> {
    value
        .as_mapping()?
        .get(serde_yaml::Value::String(key.into()))?
        .as_str()
}

fn yaml_bool_field(value: &serde_yaml::Value, key: &str) -> Option<bool> {
    value
        .as_mapping()?
        .get(serde_yaml::Value::String(key.into()))?
        .as_bool()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::markdown::ContentType;
    use crate::pid::CaptureMode;
    use chrono::{Duration, TimeZone};
    use tempfile::TempDir;

    fn with_temp_home<T>(f: impl FnOnce(&TempDir) -> T) -> T {
        let _guard = crate::test_support::home_env_lock();
        let dir = tempfile::tempdir().unwrap();
        let original_home = std::env::var_os("HOME");
        let original_userprofile = std::env::var_os("USERPROFILE");
        std::env::set_var("HOME", dir.path());
        std::env::set_var("USERPROFILE", dir.path());
        let result = f(&dir);
        if let Some(home) = original_home {
            std::env::set_var("HOME", home);
        } else {
            std::env::remove_var("HOME");
        }
        if let Some(up) = original_userprofile {
            std::env::set_var("USERPROFILE", up);
        } else {
            std::env::remove_var("USERPROFILE");
        }
        result
    }

    fn write_meeting(path: &Path, date: &str, extra: &str) {
        fs::write(
            path,
            format!(
                "---\ntitle: Test\ntype: meeting\ndate: {}\nduration: 5m\n{}---\n\nBody\n",
                date, extra
            ),
        )
        .unwrap();
    }

    fn write_job_record(
        id: &str,
        audio_path: &Path,
        state: JobState,
        output_path: Option<&Path>,
        ts: DateTime<Local>,
        archived: bool,
    ) {
        let dir = if archived {
            Config::minutes_dir().join("jobs").join("archive")
        } else {
            Config::minutes_dir().join("jobs")
        };
        fs::create_dir_all(&dir).unwrap();
        let job = ProcessingJob {
            recording_policy: None,
            id: id.into(),
            mode: CaptureMode::Meeting,
            content_type: ContentType::Meeting,
            title: Some("Test Call".into()),
            audio_path: audio_path.display().to_string(),
            output_path: output_path.map(|p| p.display().to_string()),
            state,
            stage: state.default_stage(),
            created_at: ts,
            started_at: Some(ts),
            finished_at: state.is_terminal().then_some(ts),
            notice_dismissed_at: None,
            recording_started_at: Some(ts),
            recording_finished_at: Some(ts),
            context_session_id: None,
            user_notes: None,
            pre_context: None,
            consent: None,
            consent_notice: None,
            calendar_event: None,
            template_slug: None,
            recording_health: None,
            word_count: None,
            error: (state == JobState::Failed).then(|| "boom".into()),
            owner_pid: None,
            retry_count: 0,
            crashed_while_transcribing: false,
            decode_inputs: None,
        };
        fs::write(
            dir.join(format!("{id}.json")),
            serde_json::to_string_pretty(&job).unwrap(),
        )
        .unwrap();
    }

    #[test]
    fn preview_marks_expired_successful_audio_candidates() {
        with_temp_home(|tmp| {
            let mut config = Config {
                output_dir: tmp.path().join("meetings"),
                ..Config::default()
            };
            config.retention.successful_audio_days = 30;
            fs::create_dir_all(&config.output_dir).unwrap();
            let md = config.output_dir.join("old.md");
            write_meeting(&md, "2026-04-01T09:00:00-07:00", "");
            fs::write(config.output_dir.join("old.wav"), b"mixed").unwrap();
            fs::write(config.output_dir.join("old.voice.wav"), b"voice").unwrap();
            fs::write(config.output_dir.join("old.system.wav"), b"system").unwrap();
            fs::write(config.output_dir.join(".old.embeddings"), b"embeddings").unwrap();

            let now = Local.with_ymd_and_hms(2026, 5, 12, 9, 0, 0).unwrap();
            let plan = preview_audio_retention(&config, now);

            assert_eq!(plan.items.len(), 3);
            assert_eq!(plan.totals.delete_candidate_files, 3);
            assert_eq!(
                plan.totals.delete_candidate_bytes,
                "mixedvoicesystem".len() as u64
            );
            assert!(plan.items.iter().all(|item| {
                item.action == RetentionAction::DeleteCandidate
                    && item.class == RetentionAudioClass::Successful
            }));
            assert!(!plan
                .items
                .iter()
                .any(|item| item.path.file_name().unwrap() == ".old.embeddings"));
        });
    }

    #[test]
    fn preview_keeps_pinned_audio_even_when_expired() {
        with_temp_home(|tmp| {
            let config = Config {
                output_dir: tmp.path().join("meetings"),
                ..Config::default()
            };
            fs::create_dir_all(&config.output_dir).unwrap();
            let md = config.output_dir.join("pinned.md");
            write_meeting(
                &md,
                "2026-04-01T09:00:00-07:00",
                "audio_retention: pinned\n",
            );
            fs::write(config.output_dir.join("pinned.wav"), b"mixed").unwrap();

            let now = Local.with_ymd_and_hms(2026, 5, 12, 9, 0, 0).unwrap();
            let plan = preview_audio_retention(&config, now);

            assert_eq!(plan.items.len(), 1);
            assert_eq!(plan.items[0].action, RetentionAction::Keep);
            assert_eq!(
                plan.items[0].reason,
                "audio retention pinned in frontmatter"
            );
        });
    }

    #[test]
    fn failed_or_needs_review_audio_uses_longer_window() {
        with_temp_home(|tmp| {
            let mut config = Config {
                output_dir: tmp.path().join("meetings"),
                ..Config::default()
            };
            config.retention.successful_audio_days = 30;
            config.retention.failed_audio_days = 90;
            fs::create_dir_all(&config.output_dir).unwrap();
            let md = config.output_dir.join("review.md");
            write_meeting(&md, "2026-04-01T09:00:00-07:00", "status: no-speech\n");
            fs::write(config.output_dir.join("review.wav"), b"mixed").unwrap();

            let now = Local.with_ymd_and_hms(2026, 5, 12, 9, 0, 0).unwrap();
            let plan = preview_audio_retention(&config, now);

            assert_eq!(
                plan.items[0].class,
                RetentionAudioClass::FailedOrNeedsReview
            );
            assert_eq!(plan.items[0].action, RetentionAction::Keep);
            assert_eq!(plan.items[0].reason, "within 90 day retention window");
        });
    }

    #[test]
    fn restricted_audio_uses_tighter_window_than_successful() {
        with_temp_home(|tmp| {
            let mut config = Config {
                output_dir: tmp.path().join("meetings"),
                ..Config::default()
            };
            config.retention.successful_audio_days = 30;
            config.retention.restricted_audio_days = 7;
            fs::create_dir_all(&config.output_dir).unwrap();
            let md = config.output_dir.join("board.md");
            write_meeting(
                &md,
                "2026-05-02T09:00:00-07:00",
                "sensitivity: restricted\n",
            );
            fs::write(config.output_dir.join("board.wav"), b"mixed").unwrap();

            let now = Local.with_ymd_and_hms(2026, 5, 12, 9, 0, 0).unwrap();
            let plan = preview_audio_retention(&config, now);

            assert_eq!(plan.items.len(), 1);
            assert_eq!(plan.items[0].class, RetentionAudioClass::Restricted);
            assert_eq!(plan.items[0].action, RetentionAction::DeleteCandidate);
            assert_eq!(
                plan.items[0].reason,
                "restricted (sensitive) audio older than 7 days"
            );
        });
    }

    #[test]
    fn pinned_restricted_audio_is_kept() {
        with_temp_home(|tmp| {
            let mut config = Config {
                output_dir: tmp.path().join("meetings"),
                ..Config::default()
            };
            config.retention.restricted_audio_days = 7;
            fs::create_dir_all(&config.output_dir).unwrap();
            let md = config.output_dir.join("board-pinned.md");
            write_meeting(
                &md,
                "2026-05-02T09:00:00-07:00",
                "sensitivity: restricted\naudio_retention: pinned\n",
            );
            fs::write(config.output_dir.join("board-pinned.wav"), b"mixed").unwrap();

            let now = Local.with_ymd_and_hms(2026, 5, 12, 9, 0, 0).unwrap();
            let plan = preview_audio_retention(&config, now);

            assert_eq!(plan.items.len(), 1);
            assert_eq!(plan.items[0].action, RetentionAction::Keep);
            assert_eq!(
                plan.items[0].reason,
                "audio retention pinned in frontmatter"
            );
        });
    }

    #[test]
    fn runtime_scratch_is_inventoried_but_not_delete_candidate() {
        with_temp_home(|tmp| {
            let config = Config {
                output_dir: tmp.path().join("meetings"),
                ..Config::default()
            };
            fs::create_dir_all(Config::minutes_dir().join("native-captures")).unwrap();
            fs::write(
                Config::minutes_dir().join("native-captures/call.voice.wav"),
                b"voice",
            )
            .unwrap();

            let now = Local::now();
            let plan = preview_audio_retention(&config, now);

            assert_eq!(plan.items.len(), 1);
            assert_eq!(plan.items[0].class, RetentionAudioClass::RuntimeScratch);
            assert_eq!(plan.items[0].action, RetentionAction::Keep);
            assert_eq!(plan.totals.delete_candidate_files, 0);
        });
    }

    #[test]
    fn expired_orphan_native_capture_stem_group_is_retired_atomically() {
        with_temp_home(|tmp| {
            let mut config = Config {
                output_dir: tmp.path().join("meetings"),
                ..Config::default()
            };
            config.retention.failed_audio_days = 90;
            let native_dir = Config::minutes_dir().join("native-captures");
            fs::create_dir_all(&native_dir).unwrap();
            let mov = native_dir.join("2026-01-01-call.mov");
            let voice = native_dir.join("2026-01-01-call.voice.wav");
            let system = native_dir.join("2026-01-01-call.system.wav");
            fs::write(&mov, b"mov").unwrap();
            fs::write(&voice, b"voice").unwrap();
            fs::write(&system, b"system").unwrap();

            // Simulate now 120 days in the future so every member of the orphan
            // stem group is past the 90-day retention window.
            let now = Local::now() + Duration::days(120);
            let plan = preview_audio_retention(&config, now);
            assert_eq!(plan.items.len(), 3);
            assert_eq!(plan.totals.delete_candidate_files, 3);
            assert!(plan.items.iter().all(|item| {
                item.class == RetentionAudioClass::RuntimeScratch
                    && item.action == RetentionAction::DeleteCandidate
            }));

            let removal = apply_audio_retention(&plan);
            assert_eq!(removal.removed.len(), 3);
            assert!(removal.errors.is_empty());
            assert!(!mov.exists() && !voice.exists() && !system.exists());
        });
    }

    #[test]
    fn completed_job_scratch_requires_verified_output_markdown_before_deletion() {
        with_temp_home(|tmp| {
            let config = Config {
                output_dir: tmp.path().join("meetings"),
                ..Config::default()
            };
            fs::create_dir_all(&config.output_dir).unwrap();
            let jobs_dir = Config::minutes_dir().join("jobs");
            fs::create_dir_all(&jobs_dir).unwrap();

            // Job A: Complete WITH durable saved markdown and preserved audio ->
            // safe DeleteCandidate.
            let saved_md = config.output_dir.join("2026-12-01-sync.md");
            write_meeting(&saved_md, "2026-12-01T10:00:00-08:00", "");
            let job_a_voice = jobs_dir.join("job-a.voice.wav");
            let job_a_system = jobs_dir.join("job-a.system.wav");
            let job_a_mov = jobs_dir.join("job-a.mov");
            fs::write(&job_a_voice, b"voice-a").unwrap();
            fs::write(&job_a_system, b"system-a").unwrap();
            fs::write(&job_a_mov, b"mov-a").unwrap();
            fs::write(saved_md.with_extension("voice.wav"), b"voice-a").unwrap();
            fs::write(saved_md.with_extension("system.wav"), b"system-a").unwrap();
            fs::write(saved_md.with_extension("mov"), b"mov-a").unwrap();
            write_job_record(
                "job-a",
                &job_a_voice,
                JobState::Complete,
                Some(&saved_md),
                Local::now() - Duration::days(1),
                true,
            );

            // Job B: Complete WITHOUT output markdown on disk -> must Keep!
            let missing_md = config.output_dir.join("2026-12-01-missing.md");
            let job_b_wav = jobs_dir.join("job-b.wav");
            fs::write(&job_b_wav, b"audio-b").unwrap();
            write_job_record(
                "job-b",
                &job_b_wav,
                JobState::Complete,
                Some(&missing_md),
                Local::now() - Duration::days(1),
                true,
            );

            let plan = preview_audio_retention(&config, Local::now());
            let a_items: Vec<_> = plan
                .items
                .iter()
                .filter(|i| {
                    i.path.starts_with(&jobs_dir) && i.path.to_string_lossy().contains("job-a")
                })
                .collect();
            assert_eq!(a_items.len(), 3);
            assert!(a_items
                .iter()
                .all(|i| i.action == RetentionAction::DeleteCandidate));

            let b_item = plan.items.iter().find(|i| i.path == job_b_wav).unwrap();
            assert_eq!(b_item.action, RetentionAction::Keep);
            assert!(b_item.reason.contains("output missing"));
        });
    }

    #[test]
    fn completed_job_audio_is_kept_until_every_file_is_preserved_beside_the_meeting() {
        with_temp_home(|tmp| {
            let config = Config {
                output_dir: tmp.path().join("meetings"),
                ..Config::default()
            };
            fs::create_dir_all(&config.output_dir).unwrap();
            let jobs_dir = Config::minutes_dir().join("jobs");
            fs::create_dir_all(&jobs_dir).unwrap();

            // The app died after the job was saved as Complete and before the
            // audio moved, so the jobs directory holds the only recording.
            let saved_md = config.output_dir.join("2026-12-01-sync.md");
            write_meeting(&saved_md, "2026-12-01T10:00:00-08:00", "");
            let parts = [
                ("wav", "mixed!"),
                ("voice.wav", "voice"),
                ("system.wav", "system"),
            ];
            for (ext, audio) in parts {
                fs::write(jobs_dir.join(format!("job-crash.{ext}")), audio).unwrap();
            }
            let finished = Local::now();
            write_job_record(
                "job-crash",
                &jobs_dir.join("job-crash.wav"),
                JobState::Complete,
                Some(&saved_md),
                finished,
                true,
            );

            // Far past every window, so nothing survives by age alone.
            let later = finished + Duration::days(400);
            let scratch_candidates = || -> Vec<String> {
                preview_audio_retention(&config, later)
                    .items
                    .into_iter()
                    .filter(|item| {
                        item.path.starts_with(&jobs_dir)
                            && item.action == RetentionAction::DeleteCandidate
                    })
                    .map(|item| {
                        item.path
                            .file_name()
                            .unwrap()
                            .to_string_lossy()
                            .into_owned()
                    })
                    .collect()
            };
            assert!(scratch_candidates().is_empty());
            let plan = preview_audio_retention(&config, later);
            assert!(apply_audio_retention(&plan).removed.is_empty());

            // One stem preserved and one cut short: the stem group stays whole.
            fs::write(saved_md.with_extension("voice.wav"), "voice").unwrap();
            fs::write(saved_md.with_extension("system.wav"), "sys").unwrap();
            assert!(scratch_candidates().is_empty());

            // Everything arrived, so the scratch copies are redundant.
            for (ext, audio) in parts {
                fs::write(saved_md.with_extension(ext), audio).unwrap();
            }
            assert_eq!(scratch_candidates().len(), 3);
        });
    }

    /// A completed job from 30 days ago whose three files never left the jobs
    /// directory. Returns the saved Markdown and the scratch directory.
    fn stranded_recording(config: &Config, extra: &str) -> (PathBuf, PathBuf) {
        fs::create_dir_all(&config.output_dir).unwrap();
        let scratch = Config::minutes_dir().join("jobs");
        fs::create_dir_all(&scratch).unwrap();
        let recorded = Local::now() - Duration::days(30);
        let saved_md = config.output_dir.join("stranded.md");
        write_meeting(&saved_md, &recorded.to_rfc3339(), extra);
        for ext in STRANDED {
            fs::write(scratch.join(format!("job-s.{ext}")), ext).unwrap();
        }
        write_job_record(
            "job-s",
            &scratch.join("job-s.wav"),
            JobState::Complete,
            Some(&saved_md),
            recorded,
            true,
        );
        (saved_md, scratch)
    }

    const STRANDED: [&str; 3] = ["wav", "voice.wav", "system.wav"];

    fn config_with_windows(tmp: &TempDir) -> Config {
        let mut config = Config {
            output_dir: tmp.path().join("meetings"),
            ..Config::default()
        };
        config.retention.successful_audio_days = 90;
        config.retention.restricted_audio_days = 7;
        config
    }

    #[test]
    fn retried_audio_follows_the_meetings_own_retention() {
        for (extra, expired) in [("", false), ("sensitivity: restricted\n", true)] {
            with_temp_home(|tmp| {
                let config = config_with_windows(tmp);
                let (saved_md, scratch) = stranded_recording(&config, extra);

                // Looking never moves anything.
                let plan = preview_audio_retention(&config, Local::now());
                assert_eq!(plan.totals.delete_candidate_files, 0);
                assert!(STRANDED
                    .iter()
                    .all(|ext| scratch.join(format!("job-s.{ext}")).is_file()));

                assert_eq!(retry_failed_audio_handoffs(&config), 1);
                for ext in STRANDED {
                    assert!(!scratch.join(format!("job-s.{ext}")).exists());
                    assert_eq!(
                        fs::read_to_string(saved_md.with_extension(ext)).unwrap(),
                        ext
                    );
                }
                assert_eq!(retry_failed_audio_handoffs(&config), 0, "nothing left");

                let plan = preview_audio_retention(&config, Local::now());
                let removal = apply_audio_retention(&plan);
                assert!(removal.errors.is_empty());
                assert_eq!(removal.removed.len(), if expired { 3 } else { 0 });
                assert!(saved_md.is_file(), "the meeting itself always stays");
            });
        }
    }

    #[test]
    fn retry_finishes_a_move_that_was_interrupted_halfway() {
        with_temp_home(|tmp| {
            let config = config_with_windows(tmp);
            let (saved_md, scratch) = stranded_recording(&config, "");
            // The primary file had moved when the app died; the stems had not.
            fs::rename(scratch.join("job-s.wav"), saved_md.with_extension("wav")).unwrap();

            assert_eq!(retry_failed_audio_handoffs(&config), 1);
            for ext in STRANDED {
                assert_eq!(
                    fs::read_to_string(saved_md.with_extension(ext)).unwrap(),
                    ext
                );
            }
        });
    }

    #[test]
    fn retry_that_cannot_finish_keeps_the_only_copy() {
        with_temp_home(|tmp| {
            let config = config_with_windows(tmp);
            let (saved_md, scratch) = stranded_recording(&config, "sensitivity: restricted\n");
            let assert_protected = || {
                assert_eq!(retry_failed_audio_handoffs(&config), 0);
                let plan = preview_audio_retention(&config, Local::now() + Duration::days(400));
                apply_audio_retention(&plan);
                for ext in STRANDED {
                    assert_eq!(
                        fs::read_to_string(scratch.join(format!("job-s.{ext}"))).unwrap(),
                        ext
                    );
                }
            };

            // Something that is not this recording holds one of the names.
            let taken = saved_md.with_extension("system.wav");
            fs::create_dir(&taken).unwrap();
            assert_protected();
            fs::remove_dir(&taken).unwrap();

            // Another cleanup is moving files right now.
            let lock = lock_audio_handoffs().unwrap();
            assert_protected();
            drop(lock);

            assert_eq!(retry_failed_audio_handoffs(&config), 1);
        });
    }

    #[cfg(unix)]
    #[test]
    fn retry_whose_move_fails_leaves_every_file_and_no_leftovers() {
        use std::os::unix::fs::PermissionsExt;
        with_temp_home(|tmp| {
            let config = config_with_windows(tmp);
            let (_saved_md, scratch) = stranded_recording(&config, "sensitivity: restricted\n");
            let set_mode = |mode| {
                fs::set_permissions(&config.output_dir, fs::Permissions::from_mode(mode)).unwrap()
            };
            set_mode(0o500);
            if fs::write(config.output_dir.join("probe"), "").is_ok() {
                set_mode(0o700);
                return; // Running as root, where nothing is unwritable.
            }

            let moved = retry_failed_audio_handoffs(&config);
            let plan = preview_audio_retention(&config, Local::now() + Duration::days(400));
            apply_audio_retention(&plan);
            set_mode(0o700);

            assert_eq!(moved, 0);
            for ext in STRANDED {
                assert_eq!(
                    fs::read_to_string(scratch.join(format!("job-s.{ext}"))).unwrap(),
                    ext
                );
            }
            assert_eq!(fs::read_dir(&config.output_dir).unwrap().count(), 1);
            assert_eq!(retry_failed_audio_handoffs(&config), 1, "space is back");
        });
    }

    #[test]
    fn retry_never_replaces_different_audio_or_touches_files_outside_scratch() {
        with_temp_home(|tmp| {
            let config = config_with_windows(tmp);
            let (saved_md, scratch) = stranded_recording(&config, "");
            let existing = saved_md.with_extension("wav");
            fs::write(&existing, "someone else's recording").unwrap();
            assert_eq!(retry_failed_audio_handoffs(&config), 0);
            assert_eq!(
                fs::read_to_string(&existing).unwrap(),
                "someone else's recording"
            );
            assert!(scratch.join("job-s.wav").is_file());

            let imported = tmp.path().join("my-import.wav");
            fs::write(&imported, "mine").unwrap();
            let other_md = config.output_dir.join("import.md");
            write_meeting(&other_md, "2026-12-01T10:00:00-08:00", "");
            write_job_record(
                "job-import",
                &imported,
                JobState::Complete,
                Some(&other_md),
                Local::now(),
                true,
            );
            assert_eq!(retry_failed_audio_handoffs(&config), 0);
            assert!(imported.is_file());
        });
    }

    #[test]
    fn failed_and_needs_review_job_audio_respects_failed_retention_window() {
        with_temp_home(|tmp| {
            let mut config = Config {
                output_dir: tmp.path().join("meetings"),
                ..Config::default()
            };
            config.retention.failed_audio_days = 90;
            let jobs_dir = Config::minutes_dir().join("jobs");
            fs::create_dir_all(&jobs_dir).unwrap();

            let now = Local::now();
            let recent_failed = jobs_dir.join("recent-failed.wav");
            let recent_review = jobs_dir.join("recent-review.wav");
            let expired_failed = jobs_dir.join("expired-failed.wav");
            fs::write(&recent_failed, b"rf").unwrap();
            fs::write(&recent_review, b"rr").unwrap();
            fs::write(&expired_failed, b"ef").unwrap();

            write_job_record(
                "recent-failed",
                &recent_failed,
                JobState::Failed,
                None,
                now - Duration::days(10),
                true,
            );
            write_job_record(
                "recent-review",
                &recent_review,
                JobState::NeedsReview,
                None,
                now - Duration::days(30),
                true,
            );
            write_job_record(
                "expired-failed",
                &expired_failed,
                JobState::Failed,
                None,
                now - Duration::days(120),
                true,
            );

            let plan = preview_audio_retention(&config, now);
            let by_path: HashMap<_, _> = plan.items.iter().map(|i| (i.path.clone(), i)).collect();
            assert_eq!(
                by_path[&recent_failed].class,
                RetentionAudioClass::FailedOrNeedsReview
            );
            assert_eq!(by_path[&recent_failed].action, RetentionAction::Keep);
            assert_eq!(
                by_path[&recent_review].class,
                RetentionAudioClass::FailedOrNeedsReview
            );
            assert_eq!(by_path[&recent_review].action, RetentionAction::Keep);
            assert_eq!(
                by_path[&expired_failed].class,
                RetentionAudioClass::FailedOrNeedsReview
            );
            assert_eq!(
                by_path[&expired_failed].action,
                RetentionAction::DeleteCandidate
            );
        });
    }

    #[test]
    fn active_jobs_and_active_recording_always_exclude_scratch_from_cleanup() {
        with_temp_home(|tmp| {
            let mut config = Config {
                output_dir: tmp.path().join("meetings"),
                ..Config::default()
            };
            config.retention.failed_audio_days = 1;
            let jobs_dir = Config::minutes_dir().join("jobs");
            let native_dir = Config::minutes_dir().join("native-captures");
            fs::create_dir_all(&jobs_dir).unwrap();
            fs::create_dir_all(&native_dir).unwrap();

            let active_voice = jobs_dir.join("active-job.voice.wav");
            let active_system = jobs_dir.join("active-job.system.wav");
            fs::write(&active_voice, b"v").unwrap();
            fs::write(&active_system, b"s").unwrap();
            write_job_record(
                "active-job",
                &active_voice,
                JobState::Transcribing,
                None,
                Local::now() - Duration::days(30),
                false,
            );

            let native_orphan = native_dir.join("old-call.mov");
            fs::write(&native_orphan, b"mov").unwrap();

            // Even far in the future, the active job's entire stem group stays Keep.
            let future = Local::now() + Duration::days(30);
            let plan = preview_audio_retention(&config, future);
            for path in [&active_voice, &active_system] {
                let item = plan.items.iter().find(|i| &i.path == path).unwrap();
                assert_eq!(item.action, RetentionAction::Keep);
                assert!(item.reason.contains("active processing job"));
            }
            // Meanwhile the unrelated expired orphan is a DeleteCandidate...
            let orphan_item = plan.items.iter().find(|i| i.path == native_orphan).unwrap();
            assert_eq!(orphan_item.action, RetentionAction::DeleteCandidate);

            // ...UNLESS a recording starts before preview or before apply!
            crate::pid::create().unwrap();
            let during_rec = preview_audio_retention(&config, future);
            assert_eq!(during_rec.totals.delete_candidate_files, 0);

            // Applying the stale pre-recording plan while recording is active
            // must also refuse to delete scratch audio.
            let removal = apply_audio_retention(&plan);
            assert!(native_orphan.exists());
            assert!(removal.removed.is_empty());
            assert_eq!(removal.errors.len(), 1);
            crate::pid::remove().ok();
        });
    }

    #[test]
    fn failed_captures_visible_recovery_respects_failed_retention_window() {
        with_temp_home(|tmp| {
            let mut config = Config {
                output_dir: tmp.path().join("meetings"),
                ..Config::default()
            };
            config.retention.failed_audio_days = 90;
            let failed_dir = config.output_dir.join("failed-captures");
            fs::create_dir_all(&failed_dir).unwrap();
            let recovery = failed_dir.join("2026-04-01-capture.wav");
            fs::write(&recovery, b"recovery-audio").unwrap();

            // Fresh recovery file stays Keep.
            let fresh_plan = preview_audio_retention(&config, Local::now());
            assert_eq!(fresh_plan.items.len(), 1);
            assert_eq!(
                fresh_plan.items[0].class,
                RetentionAudioClass::FailedOrNeedsReview
            );
            assert_eq!(fresh_plan.items[0].action, RetentionAction::Keep);

            // Past 90 days, recovery file becomes DeleteCandidate.
            let expired_plan = preview_audio_retention(&config, Local::now() + Duration::days(120));
            assert_eq!(
                expired_plan.items[0].class,
                RetentionAudioClass::FailedOrNeedsReview
            );
            assert_eq!(
                expired_plan.items[0].action,
                RetentionAction::DeleteCandidate
            );
        });
    }

    #[cfg(unix)]
    #[test]
    fn symlinks_in_native_captures_are_ignored_and_never_deleted() {
        with_temp_home(|tmp| {
            let mut config = Config {
                output_dir: tmp.path().join("meetings"),
                ..Config::default()
            };
            config.retention.failed_audio_days = 1;
            let outside = tmp.path().join("keep-me.wav");
            fs::write(&outside, b"important").unwrap();
            let native_dir = Config::minutes_dir().join("native-captures");
            fs::create_dir_all(&native_dir).unwrap();
            let link = native_dir.join("tricky.wav");
            std::os::unix::fs::symlink(&outside, &link).unwrap();

            let plan = preview_audio_retention(&config, Local::now() + Duration::days(30));
            assert!(plan.items.is_empty());
            assert!(outside.exists());
        });
    }
}
