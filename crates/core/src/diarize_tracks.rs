//! Local powerset speaker tracks. Local channel numbers are never global IDs.
use std::collections::BTreeSet;
use std::ops::Range;

pub(super) const FRAME_HOP: usize = 270;
pub(super) const FRAME_START: usize = 721;

#[derive(Debug)]
pub(super) struct LocalSpeakerTrack {
    pub window: usize,
    pub regions: Vec<Range<usize>>,
    // Only frames with exactly this speaker active may identify a voice.
    pub clean_regions: Vec<Range<usize>>,
}

#[derive(Clone)]
pub(super) struct Observation {
    pub embedding: Vec<f32>,
    pub window: usize,
    pub seconds: f64,
}

pub(super) struct Clustered {
    pub roots: Vec<usize>,
    pub embeddings: Vec<Vec<f32>>,
}

pub(super) struct RefinedClusters {
    /// Assigned core-cluster root for each core observation, or `None` when a
    /// tiny outlier shard abstained to `UNKNOWN`.
    pub core_roots: Vec<Option<usize>>,
    /// Whether each core observation remained in its original core cluster
    /// (reassigned shards do not supply enrollment/recognition evidence).
    pub core_evidence: Vec<bool>,
    /// Assigned core-cluster root for each short-turn candidate, or `None`
    /// when abstaining to `UNKNOWN`.
    pub short_roots: Vec<Option<usize>>,
    /// Frozen core cluster centroids indexed by root.
    pub embeddings: Vec<Vec<f32>>,
}

/// Minimum core observations in a meeting before outlier-shard consolidation
/// activates. Short recordings keep every cluster so a brief second speaker in
/// a short call is never consolidated.
const MIN_CORE_OBS_FOR_SHARD_CONSOLIDATION: usize = 15;
/// A cluster with at least this many core observations (or at least
/// [`SHARD_MAX_SPEECH_SHARE`] of total reliable clean speech) is a major
/// speaker and is never consolidated.
const MIN_MAJOR_CLUSTER_OBS: usize = 3;
const SHARD_MAX_SPEECH_SHARE: f64 = 0.03;
/// Minimum cosine similarity and runner-up margin for reassigning a shard
/// observation to a window-compatible major cluster; ties or weak leads abstain
/// to `UNKNOWN`.
const SHARD_REASSIGN_MIN_SIM: f32 = 0.25;
const SHARD_REASSIGN_MARGIN: f32 = 0.05;
/// Strict similarity floor and runner-up margin for assigning a short clean
/// turn (`0.6..1.5s`) to an already-formed frozen speaker cluster.
const SHORT_ASSIGN_MIN_SIM: f32 = 0.30;
const SHORT_ASSIGN_MARGIN: f32 = 0.08;

/// Post-clustering refinement (#1508):
/// 1. On multi-minute meetings (`observations.len() >= 15`), consolidate tiny
///    outlier shards (`< 3` observations and `< 3%` of reliable clean speech)
///    into their best window-compatible major cluster when cosine similarity
///    meets [`SHARD_REASSIGN_MIN_SIM`], or abstain to `UNKNOWN` otherwise.
/// 2. Assign short clean turns (`short_observations`) to frozen core centroids
///    only when a window-compatible speaker clears [`SHORT_ASSIGN_MIN_SIM`]
///    and beats the runner-up by at least [`SHORT_ASSIGN_MARGIN`].
///
/// Neither stage mutates core centroids or creates new speaker labels.
pub(super) fn refine_and_assign_short_turns(
    observations: &[Observation],
    short_observations: &[Observation],
    clustered: Clustered,
) -> RefinedClusters {
    use std::collections::{BTreeMap, BTreeSet};

    let n = observations.len();
    let mut core_roots: Vec<Option<usize>> = clustered.roots.iter().copied().map(Some).collect();
    let mut core_evidence = vec![true; n];

    let mut members: BTreeMap<usize, Vec<usize>> = BTreeMap::new();
    let mut cluster_windows: BTreeMap<usize, BTreeSet<usize>> = BTreeMap::new();
    let mut cluster_secs: BTreeMap<usize, f64> = BTreeMap::new();
    let mut total_core_secs = 0.0_f64;

    for (idx, &root) in clustered.roots.iter().enumerate() {
        members.entry(root).or_default().push(idx);
        cluster_windows
            .entry(root)
            .or_default()
            .insert(observations[idx].window);
        *cluster_secs.entry(root).or_insert(0.0) += observations[idx].seconds;
        total_core_secs += observations[idx].seconds;
    }

    // Stage 2A: consolidate tiny outlier shards on multi-minute meetings.
    if n >= MIN_CORE_OBS_FOR_SHARD_CONSOLIDATION {
        let min_major_secs = total_core_secs * SHARD_MAX_SPEECH_SHARE;
        let major: Vec<usize> = members
            .iter()
            .filter_map(|(&root, idxs)| {
                let secs = cluster_secs.get(&root).copied().unwrap_or(0.0);
                (idxs.len() >= MIN_MAJOR_CLUSTER_OBS || secs >= min_major_secs).then_some(root)
            })
            .collect();

        if !major.is_empty() {
            let shards: Vec<usize> = members
                .keys()
                .copied()
                .filter(|root| !major.contains(root))
                .collect();

            for shard in shards {
                cluster_windows.remove(&shard);
                if let Some(shard_members) = members.get(&shard) {
                    for &obs_idx in shard_members {
                        core_evidence[obs_idx] = false;
                        let window = observations[obs_idx].window;
                        let mut best: Option<(f32, usize)> = None;
                        let mut second_sim = -1.0_f32;
                        for &mc in &major {
                            if cluster_windows
                                .get(&mc)
                                .is_some_and(|wins| wins.contains(&window))
                            {
                                continue;
                            }
                            let sim = crate::voice::cosine_similarity(
                                &observations[obs_idx].embedding,
                                &clustered.embeddings[mc],
                            );
                            match best {
                                None => best = Some((sim, mc)),
                                Some((b_sim, b_mc))
                                    if sim.total_cmp(&b_sim).then(b_mc.cmp(&mc)).is_gt() =>
                                {
                                    second_sim = b_sim;
                                    best = Some((sim, mc));
                                }
                                Some(_) => {
                                    if sim > second_sim {
                                        second_sim = sim;
                                    }
                                }
                            }
                        }

                        match best {
                            Some((sim, mc))
                                if sim >= SHARD_REASSIGN_MIN_SIM
                                    && (sim - second_sim) >= SHARD_REASSIGN_MARGIN =>
                            {
                                core_roots[obs_idx] = Some(mc);
                                cluster_windows.entry(mc).or_default().insert(window);
                            }
                            _ => {
                                core_roots[obs_idx] = None;
                            }
                        }
                    }
                }
            }
        }
    }

    // Stage 2B: assign short clean turns against frozen active centroids.
    let active_roots: Vec<usize> = cluster_windows.keys().copied().collect();
    let mut short_roots = vec![None; short_observations.len()];
    if !active_roots.is_empty() && !short_observations.is_empty() {
        let mut order: Vec<usize> = (0..short_observations.len()).collect();
        order.sort_by(|&a, &b| {
            short_observations[b]
                .seconds
                .total_cmp(&short_observations[a].seconds)
                .then(a.cmp(&b))
        });

        for obs_idx in order {
            let obs = &short_observations[obs_idx];
            let mut best: Option<(f32, usize)> = None;
            let mut second_sim = -1.0_f32;

            for &cid in &active_roots {
                if cluster_windows
                    .get(&cid)
                    .is_some_and(|wins| wins.contains(&obs.window))
                {
                    continue;
                }
                let sim =
                    crate::voice::cosine_similarity(&obs.embedding, &clustered.embeddings[cid]);
                match best {
                    None => best = Some((sim, cid)),
                    Some((b_sim, b_cid)) if sim.total_cmp(&b_sim).then(b_cid.cmp(&cid)).is_gt() => {
                        second_sim = b_sim;
                        best = Some((sim, cid));
                    }
                    Some(_) => {
                        if sim > second_sim {
                            second_sim = sim;
                        }
                    }
                }
            }

            if let Some((best_sim, best_cid)) = best {
                if best_sim >= SHORT_ASSIGN_MIN_SIM
                    && (best_sim - second_sim) >= SHORT_ASSIGN_MARGIN
                {
                    short_roots[obs_idx] = Some(best_cid);
                    cluster_windows
                        .entry(best_cid)
                        .or_default()
                        .insert(obs.window);
                }
            }
        }
    }

    RefinedClusters {
        core_roots,
        core_evidence,
        short_roots,
        embeddings: clustered.embeddings,
    }
}

#[derive(PartialEq)]
struct Pair {
    similarity: f32,
    left: usize,
    right: usize,
    left_revision: u32,
    right_revision: u32,
}
impl Eq for Pair {}
impl PartialOrd for Pair {
    fn partial_cmp(&self, other: &Self) -> Option<std::cmp::Ordering> {
        Some(self.cmp(other))
    }
}
impl Ord for Pair {
    fn cmp(&self, other: &Self) -> std::cmp::Ordering {
        self.similarity
            .total_cmp(&other.similarity)
            .then(other.left.cmp(&self.left))
            .then(other.right.cmp(&self.right))
            .then(self.left_revision.cmp(&other.left_revision))
            .then(self.right_revision.cmp(&other.right_revision))
    }
}

/// Offline centroid agglomeration: merge the strongest compatible pair first,
/// rather than committing each arriving observation to an early template.
/// Maximum observations follows the two-hour, ten-second, three-local-slot
/// input contract. The pair queue is bounded, fallibly allocated and checked
/// for cancellation throughout construction and merging.
pub(super) fn cluster_embeddings(
    observations: &[Observation],
    threshold: f32,
    max_clusters: usize,
    mut cancelled: impl FnMut() -> bool,
) -> Result<Clustered, &'static str> {
    const MAX_OBSERVATIONS: usize = 2160;
    const MAX_PAIRS: usize = MAX_OBSERVATIONS * MAX_OBSERVATIONS;
    let count = observations.len();
    if count > MAX_OBSERVATIONS {
        return Err("diarization observation budget exceeded");
    }
    if !threshold.is_finite()
        || observations.iter().any(|o| {
            o.embedding.is_empty()
                || !o.seconds.is_finite()
                || o.seconds <= 0.0
                || o.embedding.iter().any(|v| !v.is_finite())
                || o.embedding.len() != observations[0].embedding.len()
        })
    {
        return Err("invalid diarization clustering evidence");
    }
    let mut roots: Vec<_> = (0..count).collect();
    let mut active = vec![true; count];
    let mut revisions = vec![0_u32; count];
    let mut embeddings: Vec<_> = observations.iter().map(|o| o.embedding.clone()).collect();
    let mut weights: Vec<_> = observations.iter().map(|o| o.seconds).collect();
    let mut windows: Vec<BTreeSet<usize>> = observations
        .iter()
        .map(|o| BTreeSet::from([o.window]))
        .collect();
    let mut pairs = std::collections::BinaryHeap::new();
    let queue =
        |pairs: &mut std::collections::BinaryHeap<Pair>, pair: Pair| -> Result<(), &'static str> {
            if pair.similarity <= threshold {
                return Ok(());
            }
            if pairs.len() >= MAX_PAIRS {
                return Err("diarization pair budget exceeded");
            }
            if pairs.len() == pairs.capacity() {
                pairs
                    .try_reserve(1024.min(MAX_PAIRS - pairs.len()))
                    .map_err(|_| "diarization pair allocation refused")?;
            }
            pairs.push(pair);
            Ok(())
        };
    for i in 0..count {
        if cancelled() {
            return Err("diarization cancelled");
        }
        for j in i + 1..count {
            if observations[i].window == observations[j].window {
                continue;
            }
            queue(
                &mut pairs,
                Pair {
                    similarity: crate::voice::cosine_similarity(&embeddings[i], &embeddings[j]),
                    left: i,
                    right: j,
                    left_revision: 0,
                    right_revision: 0,
                },
            )?;
        }
    }
    while let Some(pair) = pairs.pop() {
        if cancelled() {
            return Err("diarization cancelled");
        }
        let (i, j) = (pair.left, pair.right);
        if !active[i]
            || !active[j]
            || pair.left_revision != revisions[i]
            || pair.right_revision != revisions[j]
            || !windows[i].is_disjoint(&windows[j])
        {
            continue;
        }
        let total = weights[i] + weights[j];
        for dimension in 0..embeddings[i].len() {
            embeddings[i][dimension] = ((embeddings[i][dimension] as f64 * weights[i]
                + embeddings[j][dimension] as f64 * weights[j])
                / total) as f32;
        }
        weights[i] = total;
        active[j] = false;
        revisions[i] += 1;
        let other = std::mem::take(&mut windows[j]);
        windows[i].extend(other);
        for root in &mut roots {
            if *root == j {
                *root = i;
            }
        }
        for k in 0..count {
            if k == i || !active[k] || !windows[i].is_disjoint(&windows[k]) {
                continue;
            }
            let (left, right) = (i.min(k), i.max(k));
            queue(
                &mut pairs,
                Pair {
                    similarity: crate::voice::cosine_similarity(
                        &embeddings[left],
                        &embeddings[right],
                    ),
                    left,
                    right,
                    left_revision: revisions[left],
                    right_revision: revisions[right],
                },
            )?;
        }
    }
    if active.iter().filter(|&&value| value).count() > max_clusters {
        return Err("diarization speaker-template budget exceeded");
    }
    Ok(Clustered { roots, embeddings })
}

fn append_range(ranges: &mut Vec<Range<usize>>, range: Range<usize>) {
    if range.is_empty() {
        return;
    }
    if let Some(last) = ranges.last_mut() {
        if last.end == range.start {
            last.end = range.end;
            return;
        }
    }
    ranges.push(range);
}

/// The seven classes encode silence, three singletons, then three pairs.
/// Retain both speakers during overlap, but never feed mixed frames to an
/// embedding. The clock resets to the real start of each model input window.
pub(super) fn decode_window(
    window: usize,
    total_samples: usize,
    classes: &[usize],
    remaining_regions: usize,
) -> Result<Vec<LocalSpeakerTrack>, &'static str> {
    const MASKS: [u8; 7] = [0, 1, 2, 4, 3, 5, 6];
    let mut tracks: Vec<_> = (0..3)
        .map(|_| LocalSpeakerTrack {
            window,
            regions: Vec::new(),
            clean_regions: Vec::new(),
        })
        .collect();
    let mut regions = 0;
    for (index, &class) in classes.iter().enumerate() {
        let mask = *MASKS
            .get(class)
            .ok_or("invalid diarization powerset class")?;
        let start = window
            .saturating_add(FRAME_START)
            .saturating_add(index.saturating_mul(FRAME_HOP))
            .min(total_samples);
        let end = start.saturating_add(FRAME_HOP).min(total_samples);
        for (speaker, track) in tracks.iter_mut().enumerate() {
            if mask & (1 << speaker) == 0 || start == end {
                continue;
            }
            let before = track.regions.len() + track.clean_regions.len();
            append_range(&mut track.regions, start..end);
            if mask.count_ones() == 1 {
                append_range(&mut track.clean_regions, start..end);
            }
            regions += track.regions.len() + track.clean_regions.len() - before;
            if regions > remaining_regions {
                return Err("diarization segment budget exceeded");
            }
        }
    }
    tracks.retain(|track| !track.regions.is_empty());
    Ok(tracks)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn observation(embedding: &[f32], window: usize) -> Observation {
        Observation {
            embedding: embedding.to_vec(),
            window,
            seconds: 3.0,
        }
    }

    #[test]
    fn local_speakers_cannot_collapse_even_with_identical_embeddings() {
        let result = cluster_embeddings(
            &[observation(&[1., 0.], 0), observation(&[1., 0.], 0)],
            0.4,
            64,
            || false,
        )
        .unwrap();
        assert_ne!(result.roots[0], result.roots[1]);
        assert_eq!(result.embeddings[0], vec![1., 0.]);
    }

    #[test]
    fn local_channel_permutation_does_not_permute_global_identity() {
        let result = cluster_embeddings(
            &[
                observation(&[1., 0.], 0),
                observation(&[0., 1.], 0),
                observation(&[0., 1.], 160_000),
                observation(&[1., 0.], 160_000),
            ],
            0.4,
            64,
            || false,
        )
        .unwrap();
        assert_eq!(result.roots[0], result.roots[3]);
        assert_eq!(result.roots[1], result.roots[2]);
        assert_ne!(result.roots[0], result.roots[1]);
    }

    #[test]
    fn transitive_merge_retains_all_cannot_link_windows() {
        let result = cluster_embeddings(
            &[
                observation(&[1., 0.], 0),
                observation(&[1., 0.], 1),
                observation(&[1., 0.], 1),
            ],
            0.3,
            64,
            || false,
        )
        .unwrap();
        assert_ne!(result.roots[1], result.roots[2]);
    }

    #[test]
    fn global_best_pair_prevents_an_early_ambiguous_merge() {
        let input = [
            observation(&[0.8, 0.6], 0),
            observation(&[1., 0.], 1),
            observation(&[0.8, 0.6], 1),
        ];
        let result = cluster_embeddings(&input, 0.4, 64, || false).unwrap();
        assert_eq!(result.roots[0], result.roots[2]);
        assert_ne!(result.roots[0], result.roots[1]);
    }

    #[test]
    fn clustering_is_cancelled_bounded_and_rejects_nonfinite_evidence() {
        let input = [observation(&[1., 0.], 0), observation(&[0., 1.], 0)];
        assert!(cluster_embeddings(&input, 0.4, 1, || false).is_err());
        assert!(cluster_embeddings(&input, 0.4, 64, || true).is_err());
        assert!(cluster_embeddings(&[observation(&[f32::NAN], 0)], 0.4, 64, || false).is_err());
        assert!(cluster_embeddings(&vec![observation(&[1.], 0); 2161], 0.4, 64, || false).is_err());
        assert!(cluster_embeddings(&[], 0.4, 64, || false)
            .unwrap()
            .roots
            .is_empty());
    }

    #[test]
    fn adjacent_speaker_change_survives_without_silence() {
        let tracks = decode_window(0, 160_000, &[1, 1, 2, 2], 100).unwrap();
        assert_eq!(tracks.len(), 2);
        assert_eq!(tracks[0].regions, vec![721..1261]);
        assert_eq!(tracks[1].regions, vec![1261..1801]);
    }

    #[test]
    fn all_overlap_pairs_keep_both_tracks_and_no_identity_audio() {
        for class in 4..7 {
            let tracks = decode_window(0, 160_000, &[class], 100).unwrap();
            assert_eq!(tracks.len(), 2);
            assert!(tracks.iter().all(|track| track.regions.len() == 1
                && track.regions[0] == (721..991)
                && track.clean_regions.is_empty()));
        }
    }

    #[test]
    fn overlap_is_removed_only_from_embedding_regions() {
        let tracks = decode_window(0, 160_000, &[1, 4, 1, 2], 100).unwrap();
        assert_eq!(tracks[0].regions, vec![721..1531]);
        assert_eq!(tracks[0].clean_regions, vec![721..991, 1261..1531]);
        assert_eq!(tracks[1].regions, vec![991..1261, 1531..1801]);
        assert_eq!(tracks[1].clean_regions, vec![1531..1801]);
    }

    #[test]
    fn ten_minute_clock_and_padded_tail_use_audio_coordinates() {
        for window in (0..10_240_000).step_by(160_000) {
            let tracks = decode_window(window, 10_240_000, &[1; 589], 10).unwrap();
            assert_eq!(tracks[0].window, window);
            assert_eq!(tracks[0].regions[0].start, window + FRAME_START);
            assert!(tracks[0].regions[0].end <= window + 160_000);
        }
        let tracks = decode_window(160_000, 161_000, &[1; 589], 10).unwrap();
        assert_eq!(tracks[0].regions, vec![160_721..161_000]);
        assert!(decode_window(160_000, 160_100, &[1; 589], 10)
            .unwrap()
            .is_empty());
    }

    #[test]
    fn rejects_bad_classes_and_fragment_budget() {
        assert!(decode_window(0, 160_000, &[7], 100).is_err());
        assert!(decode_window(0, 160_000, &[1, 0, 1], 3).is_err());
    }

    #[test]
    fn short_recording_never_consolidates_brief_second_speaker() {
        // Only 5 core observations total (< MIN_CORE_OBS_FOR_SHARD_CONSOLIDATION):
        // Speaker B has a single observation and must remain its own speaker.
        let obs = vec![
            observation(&[1., 0.], 0),
            observation(&[1., 0.], 1),
            observation(&[1., 0.], 2),
            observation(&[1., 0.], 3),
            observation(&[0., 1.], 4),
        ];
        let clustered = cluster_embeddings(&obs, 0.4, 64, || false).unwrap();
        let refined = refine_and_assign_short_turns(&obs, &[], clustered);
        assert_eq!(refined.core_roots[0], refined.core_roots[3]);
        assert!(refined.core_roots[4].is_some());
        assert_ne!(refined.core_roots[0], refined.core_roots[4]);
        assert!(refined.core_evidence.iter().all(|&keep| keep));
    }

    #[test]
    fn multi_minute_meeting_consolidates_outlier_shards_without_polluting_evidence() {
        // Two major speakers (12 + 8 = 20 observations, 60s total) plus three 1-obs shards
        // (1.8s each, ~2.75% < 3% share) on orthogonal residual axes so they remain separate
        // singleton shards after Stage 1:
        // - shard A (window 30): similar to speaker 1 (sim = 0.35), no window conflict -> reassigned
        // - shard B (window 31): orthogonal to both speakers (sim = 0.0) -> abstains to UNKNOWN
        // - shard C (window 0): similar to speaker 1, but shares window 0 with speaker 1 -> abstains
        let mut obs = Vec::new();
        for w in 0..12 {
            obs.push(observation(&[1., 0., 0., 0., 0.], w));
        }
        for w in 12..20 {
            obs.push(observation(&[0., 1., 0., 0., 0.], w));
        }
        let shard_a = obs.len();
        obs.push(Observation {
            embedding: vec![0.35, 0.0, 0.9367, 0.0, 0.0],
            window: 30,
            seconds: 1.8,
        });
        let shard_b = obs.len();
        obs.push(Observation {
            embedding: vec![0.0, 0.0, 0.0, 1.0, 0.0],
            window: 31,
            seconds: 1.8,
        });
        let shard_c = obs.len();
        obs.push(Observation {
            embedding: vec![0.9, 0.0, 0.0, 0.0, 0.4359],
            window: 0,
            seconds: 1.8,
        });

        let clustered = cluster_embeddings(&obs, 0.4, 64, || false).unwrap();
        let major_a = clustered.roots[0];
        let major_b = clustered.roots[12];
        assert_ne!(major_a, major_b);
        assert_ne!(clustered.roots[shard_a], major_a);
        assert_ne!(clustered.roots[shard_a], clustered.roots[shard_b]);
        assert_ne!(clustered.roots[shard_a], clustered.roots[shard_c]);
        assert_ne!(clustered.roots[shard_b], clustered.roots[shard_c]);

        let refined = refine_and_assign_short_turns(&obs, &[], clustered);
        assert_eq!(refined.core_roots[shard_a], Some(major_a));
        assert_eq!(refined.core_roots[shard_b], None);
        assert_eq!(refined.core_roots[shard_c], None);
        // Reassigned or abstained shards must not pollute enrollment evidence.
        assert!(!refined.core_evidence[shard_a]);
        assert!(!refined.core_evidence[shard_b]);
        assert!(!refined.core_evidence[shard_c]);
        // Core major observations keep their enrollment evidence.
        assert!(refined.core_evidence[0]);
        assert!(refined.core_evidence[12]);
    }

    #[test]
    fn short_turns_require_confidence_margin_and_window_exclusivity() {
        let obs = vec![
            observation(&[1., 0., 0.], 0),
            observation(&[1., 0., 0.], 1),
            observation(&[1., 0., 0.], 2),
            observation(&[0., 1., 0.], 3),
            observation(&[0., 1., 0.], 4),
            observation(&[0., 1., 0.], 5),
        ];
        let clustered = cluster_embeddings(&obs, 0.4, 64, || false).unwrap();
        let spk_a = clustered.roots[0];
        let centroid_a_before = clustered.embeddings[spk_a].clone();

        let shorts = vec![
            // Clear match to speaker A in a free window -> assigned to speaker A.
            Observation {
                embedding: vec![0.9, 0.1, 0.424],
                window: 10,
                seconds: 1.0,
            },
            // Ambiguous midpoint between A and B (margin < 0.08) -> abstains.
            Observation {
                embedding: vec![0.707, 0.707, 0.0],
                window: 11,
                seconds: 1.0,
            },
            // Strong match to A, but A already occupies window 0 -> cannot collide.
            Observation {
                embedding: vec![0.95, 0.05, 0.308],
                window: 0,
                seconds: 1.0,
            },
            // Below similarity floor -> abstains.
            Observation {
                embedding: vec![0.2, 0.0, 0.98],
                window: 12,
                seconds: 1.0,
            },
        ];

        let refined = refine_and_assign_short_turns(&obs, &shorts, clustered);
        assert_eq!(refined.short_roots[0], Some(spk_a));
        assert_eq!(refined.short_roots[1], None);
        assert_eq!(refined.short_roots[2], None);
        assert_eq!(refined.short_roots[3], None);
        // Frozen core centroids must never be mutated by short-turn assignment.
        assert_eq!(refined.embeddings[spk_a], centroid_a_before);
    }

    #[test]
    fn outlier_shard_abstains_on_ambiguous_tie_between_major_clusters() {
        // Two major speakers A=[1,0,0] and B=[0,1,0] with enough speech that a
        // 1-observation cluster is < 3% of total clean speech (an outlier shard).
        let mut obs = Vec::new();
        for w in 0..20 {
            obs.push(observation(&[1.0, 0.0, 0.0], w));
        }
        for w in 20..40 {
            obs.push(observation(&[0.0, 1.0, 0.0], w));
        }
        // Shard observation equidistant between A and B (sim=0.30 to both,
        // third orthogonal component so it forms its own outlier shard).
        let tied_shard_idx = obs.len();
        obs.push(observation(&[0.30, 0.30, 0.9055], 50));

        let clustered = cluster_embeddings(&obs, 0.45, 64, || false).unwrap();
        let refined = refine_and_assign_short_turns(&obs, &[], clustered);
        assert_eq!(
            refined.core_roots[tied_shard_idx], None,
            "tied outlier shard must abstain to UNKNOWN instead of breaking ties by cluster ID"
        );
    }
}
