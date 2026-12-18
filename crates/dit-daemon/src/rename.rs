//! Settled vanish-then-similar-file rename detection for tracked main sets.
//!
//! [`RenameTracker`] is a pure state machine fed the current clock by its caller:
//!
//! 1. When a tracked main set file settles as gone (after [`crate::settle::SET_QUIET_MS`], so Live's
//!    atomic rename-to-backup-then-create save never enters here), [`RenameTracker::record_vanished`]
//!    remembers its `set_id`, path, and last known [`SetMeta`] for [`RENAME_WINDOW_MS`].
//! 2. When an untracked set file settles in the same repo while a tracked set is still absent on
//!    disk, [`RenameTracker::match_new_set`] scores structural similarity via
//!    [`structural_similarity`] and proposes a rename when the best match clears
//!    [`SIMILARITY_THRESHOLD`].
//! 3. Pending proposals stay held until explicitly resolved via [`RenameTracker::accept`] or
//!    [`RenameTracker::decline`], or invalidated because the old file reappeared or the new file
//!    vanished. Declined pairs are remembered so they are never proposed again.

use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};

use dit_core::{ClipCounts, SetMeta, StructureTrack};

/// How long a settled vanished tracked set remains eligible to correlate with a newly settled set.
pub const RENAME_WINDOW_MS: i64 = 120_000;

/// Minimum structural similarity in `[0.0, 1.0]` required to emit a [`RenameProposal`].
pub const SIMILARITY_THRESHOLD: f32 = 0.65;

/// Denominator floor so sparse metadata (such as only default tempo and time signature with no
/// tracks or devices) cannot normalize to a high score on its own.
const MIN_EVIDENCE_WEIGHT: f32 = 0.50;

const WEIGHT_TRACKS: f32 = 0.40;
const WEIGHT_TRACKS_COUNT_FALLBACK: f32 = 0.10;
const WEIGHT_DEVICES: f32 = 0.25;
const WEIGHT_TEMPO: f32 = 0.12;
const WEIGHT_TIME_SIGNATURE: f32 = 0.06;
const WEIGHT_KEY: f32 = 0.08;
const WEIGHT_CLIPS: f32 = 0.06;
const WEIGHT_SCENES: f32 = 0.03;

/// A candidate rename between a vanished tracked main set and a newly settled untracked file.
#[derive(Debug, Clone, PartialEq)]
pub struct RenameProposal {
    pub repo: PathBuf,
    pub old_set_id: String,
    pub old_file: PathBuf,
    pub new_file: PathBuf,
    pub confidence: f32,
}

/// What evaluating a newly settled untracked set against vanished tracked sets produced.
#[derive(Debug, Clone, PartialEq)]
pub enum MatchOutcome {
    /// A new rename proposal was created and should be emitted.
    Proposed(RenameProposal),
    /// A proposal for this new file is already pending; hold it without emitting a duplicate.
    AlreadyPending,
    /// No vanished set matched above [`SIMILARITY_THRESHOLD`]; treat as a normal new set.
    NoMatch,
}

#[derive(Debug, Clone)]
struct VanishedSet {
    repo: PathBuf,
    set_id: String,
    file: PathBuf,
    meta: SetMeta,
    vanished_at: i64,
}

#[derive(Debug, Clone, PartialEq, Eq, Hash)]
struct PairKey {
    repo: PathBuf,
    old_set_id: String,
    new_file: PathBuf,
}

/// Tracks settled vanished main sets, pending rename proposals, and declined pairs.
#[derive(Debug, Default)]
pub struct RenameTracker {
    vanished: HashMap<(PathBuf, String), VanishedSet>,
    pending: HashMap<PairKey, RenameProposal>,
    declined: HashSet<PairKey>,
}

impl RenameTracker {
    pub fn new() -> Self {
        Self::default()
    }

    /// Expires unmatched vanished entries older than [`RENAME_WINDOW_MS`].
    pub fn prune(&mut self, now: i64) {
        self.vanished.retain(|_, entry| {
            let age = now.saturating_sub(entry.vanished_at);
            (0..=RENAME_WINDOW_MS).contains(&age)
        });
    }

    /// Records that a tracked main set file settled as gone on disk at `now`.
    pub fn record_vanished(
        &mut self,
        repo: PathBuf,
        set_id: String,
        file: PathBuf,
        meta: SetMeta,
        now: i64,
    ) {
        self.vanished.insert(
            (repo.clone(), set_id.clone()),
            VanishedSet {
                repo,
                set_id,
                file,
                meta,
                vanished_at: now,
            },
        );
    }

    /// Clears any vanished record and pending proposal whose `old_file` is `file` (the file is
    /// present on disk again).
    pub fn note_present(&mut self, repo: &Path, file: &Path) {
        self.vanished
            .retain(|_, entry| !(entry.repo == repo && entry.file == file));
        self.pending
            .retain(|_, proposal| !(proposal.repo == repo && proposal.old_file == file));
    }

    /// Clears any pending proposal targeting `new_file` when that candidate file itself vanishes.
    pub fn note_new_file_gone(&mut self, repo: &Path, new_file: &Path) {
        self.pending
            .retain(|_, proposal| !(proposal.repo == repo && proposal.new_file == new_file));
    }

    /// Whether `repo` currently has any vanished tracked sets or pending rename proposals.
    pub fn has_activity_in(&self, repo: &Path) -> bool {
        self.vanished.values().any(|entry| entry.repo == repo)
            || self.pending.values().any(|p| p.repo == repo)
    }

    /// Whether a rename proposal targeting `new_file` inside `repo` is currently pending.
    pub fn has_pending_for(&self, repo: &Path, new_file: &Path) -> bool {
        self.pending
            .values()
            .any(|p| p.repo == repo && p.new_file == new_file)
    }

    /// All currently pending rename proposals, sorted deterministically.
    pub fn pending_proposals(&self) -> Vec<RenameProposal> {
        let mut out: Vec<RenameProposal> = self.pending.values().cloned().collect();
        out.sort_by(|a, b| {
            a.repo
                .cmp(&b.repo)
                .then_with(|| a.old_set_id.cmp(&b.old_set_id))
                .then_with(|| a.new_file.cmp(&b.new_file))
        });
        out
    }

    /// Evaluates a newly settled untracked file `new_file` with parsed `new_meta` in `repo` at
    /// `now`. `file_exists` checks whether an old file has reappeared on disk.
    pub fn match_new_set(
        &mut self,
        repo: &Path,
        new_file: &Path,
        new_meta: &SetMeta,
        now: i64,
        file_exists: impl Fn(&Path) -> bool,
    ) -> MatchOutcome {
        self.prune(now);

        // Drop any vanished set or pending proposal whose old file reappeared on disk.
        let reappeared: Vec<PathBuf> = self
            .vanished
            .values()
            .filter(|entry| entry.repo == repo && file_exists(&entry.file))
            .map(|entry| entry.file.clone())
            .chain(
                self.pending
                    .values()
                    .filter(|proposal| proposal.repo == repo && file_exists(&proposal.old_file))
                    .map(|proposal| proposal.old_file.clone()),
            )
            .collect();
        for path in reappeared {
            self.note_present(repo, &path);
        }

        // If a proposal is already pending for this new file, hold without spamming duplicates.
        if self
            .pending
            .values()
            .any(|proposal| proposal.repo == repo && proposal.new_file == new_file)
        {
            return MatchOutcome::AlreadyPending;
        }

        let mut best: Option<(&VanishedSet, f32)> = None;
        for entry in self.vanished.values() {
            if entry.repo != repo {
                continue;
            }
            if entry.file == new_file {
                continue;
            }
            let pair = PairKey {
                repo: repo.to_path_buf(),
                old_set_id: entry.set_id.clone(),
                new_file: new_file.to_path_buf(),
            };
            if self.declined.contains(&pair) {
                continue;
            }
            // Do not double-propose a vanished set that already has an active proposal.
            if self
                .pending
                .values()
                .any(|p| p.repo == repo && p.old_set_id == entry.set_id)
            {
                continue;
            }
            let score = structural_similarity(&entry.meta, new_meta);
            if score < SIMILARITY_THRESHOLD {
                continue;
            }
            let beats = best.is_none_or(|(held, held_score)| {
                score > held_score
                    || (score == held_score
                        && (entry.vanished_at > held.vanished_at
                            || (entry.vanished_at == held.vanished_at
                                && entry.set_id < held.set_id)))
            });
            if beats {
                best = Some((entry, score));
            }
        }

        let Some((matched, confidence)) = best else {
            return MatchOutcome::NoMatch;
        };

        let proposal = RenameProposal {
            repo: repo.to_path_buf(),
            old_set_id: matched.set_id.clone(),
            old_file: matched.file.clone(),
            new_file: new_file.to_path_buf(),
            confidence,
        };
        let key = PairKey {
            repo: repo.to_path_buf(),
            old_set_id: proposal.old_set_id.clone(),
            new_file: proposal.new_file.clone(),
        };
        self.pending.insert(key, proposal.clone());
        MatchOutcome::Proposed(proposal)
    }

    /// Accepts a pending rename proposal, clearing it and its vanished record.
    pub fn accept(
        &mut self,
        repo: &Path,
        old_set_id: &str,
        new_file: &Path,
    ) -> Option<RenameProposal> {
        let key = PairKey {
            repo: repo.to_path_buf(),
            old_set_id: old_set_id.to_string(),
            new_file: new_file.to_path_buf(),
        };
        let proposal = self.pending.remove(&key)?;
        self.vanished
            .remove(&(repo.to_path_buf(), old_set_id.to_string()));
        self.pending.retain(|_, p| {
            !(p.repo == repo && (p.old_set_id == old_set_id || p.new_file == new_file))
        });
        Some(proposal)
    }

    /// Declines a rename proposal, clearing it and recording the pair so it will never be
    /// re-proposed. Returns `true` when a pending proposal matched and was cleared.
    pub fn decline(&mut self, repo: &Path, old_set_id: &str, new_file: &Path) -> bool {
        let key = PairKey {
            repo: repo.to_path_buf(),
            old_set_id: old_set_id.to_string(),
            new_file: new_file.to_path_buf(),
        };
        self.declined.insert(key.clone());
        self.pending.remove(&key).is_some()
    }
}

/// Structural similarity in `[0.0, 1.0]` between two sets' [`SetMeta`], combining tracks, devices,
/// tempo, time signature, musical key, and clip/scene counts.
pub fn structural_similarity(a: &SetMeta, b: &SetMeta) -> f32 {
    let mut weighted_sum = 0.0_f32;
    let mut total_weight = 0.0_f32;

    // Tracks (or track-count fallback when neither side has detailed structure).
    let a_tracks = a
        .structure
        .as_ref()
        .map(|s| s.tracks.as_slice())
        .unwrap_or(&[]);
    let b_tracks = b
        .structure
        .as_ref()
        .map(|s| s.tracks.as_slice())
        .unwrap_or(&[]);
    if !a_tracks.is_empty() || !b_tracks.is_empty() {
        weighted_sum += WEIGHT_TRACKS * tracks_similarity(a_tracks, b_tracks);
        total_weight += WEIGHT_TRACKS;
    } else if let Some(score) = optional_count_similarity(a.tracks_count, b.tracks_count) {
        weighted_sum += WEIGHT_TRACKS_COUNT_FALLBACK * score;
        total_weight += WEIGHT_TRACKS_COUNT_FALLBACK;
    }

    // Devices across all tracks (plus plugin names not already listed on tracks).
    let a_devices = collect_devices(a);
    let b_devices = collect_devices(b);
    if let Some(score) = device_bag_similarity(&a_devices, &b_devices) {
        weighted_sum += WEIGHT_DEVICES * score;
        total_weight += WEIGHT_DEVICES;
    }

    // Tempo.
    if let Some(score) = tempo_similarity(a.tempo.as_deref(), b.tempo.as_deref()) {
        weighted_sum += WEIGHT_TEMPO * score;
        total_weight += WEIGHT_TEMPO;
    }

    // Time signature.
    if let Some(score) =
        text_field_similarity(a.time_signature.as_deref(), b.time_signature.as_deref())
    {
        weighted_sum += WEIGHT_TIME_SIGNATURE * score;
        total_weight += WEIGHT_TIME_SIGNATURE;
    }

    // Musical key (root note + scale).
    if let Some(score) = key_similarity(a, b) {
        weighted_sum += WEIGHT_KEY * score;
        total_weight += WEIGHT_KEY;
    }

    // Clip counts.
    let a_clips = a.structure.as_ref().and_then(|s| s.clips);
    let b_clips = b.structure.as_ref().and_then(|s| s.clips);
    if let Some(score) = clips_similarity(a_clips, b_clips) {
        weighted_sum += WEIGHT_CLIPS * score;
        total_weight += WEIGHT_CLIPS;
    }

    // Scene count.
    let a_scenes = a
        .scenes_count
        .or_else(|| a.structure.as_ref().and_then(|s| s.scenes));
    let b_scenes = b
        .scenes_count
        .or_else(|| b.structure.as_ref().and_then(|s| s.scenes));
    if let Some(score) = optional_count_similarity(a_scenes, b_scenes) {
        weighted_sum += WEIGHT_SCENES * score;
        total_weight += WEIGHT_SCENES;
    }

    if total_weight == 0.0 {
        return 0.0;
    }
    (weighted_sum / total_weight.max(MIN_EVIDENCE_WEIGHT)).clamp(0.0, 1.0)
}

fn tracks_similarity(a: &[StructureTrack], b: &[StructureTrack]) -> f32 {
    if a.is_empty() || b.is_empty() {
        return 0.0;
    }
    let mut pairs: Vec<(f32, usize, usize)> = Vec::new();
    for (i, ta) in a.iter().enumerate() {
        for (j, tb) in b.iter().enumerate() {
            let sim = track_similarity(ta, tb);
            if sim > 0.0 {
                pairs.push((sim, i, j));
            }
        }
    }
    pairs.sort_by(|x, y| {
        y.0.total_cmp(&x.0)
            .then_with(|| x.1.cmp(&y.1))
            .then_with(|| x.2.cmp(&y.2))
    });
    let mut used_a = vec![false; a.len()];
    let mut used_b = vec![false; b.len()];
    let mut matched = 0.0_f32;
    for (sim, i, j) in pairs {
        if used_a[i] || used_b[j] {
            continue;
        }
        used_a[i] = true;
        used_b[j] = true;
        matched += sim;
    }
    (2.0 * matched) / (a.len() + b.len()) as f32
}

fn track_similarity(a: &StructureTrack, b: &StructureTrack) -> f32 {
    if a.kind != b.kind {
        return 0.0;
    }
    let same_name = !a.name.trim().is_empty() && a.name.trim().eq_ignore_ascii_case(b.name.trim());
    let same_id = a.id.is_some() && a.id == b.id;
    match (same_name, same_id) {
        (true, true) => 1.0,
        (true, false) => {
            if a.id.is_none() || b.id.is_none() {
                1.0
            } else {
                0.85
            }
        }
        (false, true) => {
            let dev = device_bag_similarity(&a.devices, &b.devices).unwrap_or(0.5);
            0.75 + 0.25 * dev
        }
        (false, false) => 0.0,
    }
}

fn collect_devices(meta: &SetMeta) -> Vec<String> {
    let Some(structure) = &meta.structure else {
        return Vec::new();
    };
    let mut devices = Vec::new();
    let mut seen_lower = HashSet::new();
    for track in &structure.tracks {
        for device in &track.devices {
            let trimmed = device.trim();
            if !trimmed.is_empty() {
                seen_lower.insert(trimmed.to_lowercase());
                devices.push(trimmed.to_string());
            }
        }
    }
    if let Some(plugins) = &structure.plugins {
        for name in plugins.keys() {
            let trimmed = name.trim();
            if !trimmed.is_empty() && seen_lower.insert(trimmed.to_lowercase()) {
                devices.push(trimmed.to_string());
            }
        }
    }
    devices
}

fn device_bag_similarity(a: &[String], b: &[String]) -> Option<f32> {
    if a.is_empty() && b.is_empty() {
        return None;
    }
    if a.is_empty() || b.is_empty() {
        return Some(0.0);
    }
    let mut counts_a: HashMap<String, usize> = HashMap::new();
    for dev in a {
        *counts_a.entry(dev.trim().to_lowercase()).or_default() += 1;
    }
    let mut counts_b: HashMap<String, usize> = HashMap::new();
    for dev in b {
        *counts_b.entry(dev.trim().to_lowercase()).or_default() += 1;
    }
    let overlap: usize = counts_a
        .iter()
        .map(|(dev, count_a)| (*count_a).min(counts_b.get(dev).copied().unwrap_or(0)))
        .sum();
    Some((2 * overlap) as f32 / (a.len() + b.len()) as f32)
}

fn tempo_similarity(a: Option<&str>, b: Option<&str>) -> Option<f32> {
    let a = a.and_then(|s| s.trim().parse::<f64>().ok());
    let b = b.and_then(|s| s.trim().parse::<f64>().ok());
    match (a, b) {
        (None, None) => None,
        (Some(_), None) | (None, Some(_)) => Some(0.0),
        (Some(ta), Some(tb)) => {
            let diff = (ta - tb).abs();
            let sim = if diff <= 0.05 {
                1.0
            } else {
                (1.0 - (diff / 5.0)).clamp(0.0, 1.0)
            };
            Some(sim as f32)
        }
    }
}

fn text_field_similarity(a: Option<&str>, b: Option<&str>) -> Option<f32> {
    let a = a.map(str::trim).filter(|s| !s.is_empty());
    let b = b.map(str::trim).filter(|s| !s.is_empty());
    match (a, b) {
        (None, None) => None,
        (Some(x), Some(y)) if x.eq_ignore_ascii_case(y) => Some(1.0),
        _ => Some(0.0),
    }
}

fn key_similarity(a: &SetMeta, b: &SetMeta) -> Option<f32> {
    let root = text_field_similarity(a.root_note.as_deref(), b.root_note.as_deref());
    let scale = text_field_similarity(a.scale.as_deref(), b.scale.as_deref());
    match (root, scale) {
        (None, None) => None,
        (Some(r), None) => Some(r),
        (None, Some(s)) => Some(s),
        (Some(r), Some(s)) => Some(0.5 * (r + s)),
    }
}

fn clips_similarity(a: Option<ClipCounts>, b: Option<ClipCounts>) -> Option<f32> {
    let total = |c: ClipCounts| c.audio.max(0) + c.midi.max(0);
    match (a, b) {
        (None, None) => None,
        (Some(ca), Some(cb)) if total(ca) == 0 && total(cb) == 0 => None,
        (Some(ca), Some(cb)) => {
            let denom = total(ca) + total(cb);
            if denom == 0 {
                return None;
            }
            let overlap = ca.audio.max(0).min(cb.audio.max(0)) + ca.midi.max(0).min(cb.midi.max(0));
            Some((2 * overlap) as f32 / denom as f32)
        }
        (Some(c), None) | (None, Some(c)) => (total(c) > 0).then_some(0.0),
    }
}

fn optional_count_similarity(a: Option<i64>, b: Option<i64>) -> Option<f32> {
    match (a, b) {
        (None, None) => None,
        (Some(x), Some(y)) if x <= 0 && y <= 0 => None,
        (Some(x), Some(y)) if x > 0 && y > 0 => Some(x.min(y) as f32 / x.max(y) as f32),
        (Some(x), None) | (None, Some(x)) => (x > 0).then_some(0.0),
        _ => Some(0.0),
    }
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeMap;

    use dit_core::{PluginInfo, SetStructure, TrackKind};

    use super::*;

    fn track(id: i64, kind: TrackKind, name: &str, devices: &[&str]) -> StructureTrack {
        StructureTrack {
            kind,
            name: name.to_string(),
            devices: devices.iter().map(|d| (*d).to_string()).collect(),
            id: Some(id),
            group_id: None,
            color: None,
        }
    }

    fn house_set() -> SetMeta {
        let mut plugins = BTreeMap::new();
        plugins.insert(
            "Serum".to_string(),
            PluginInfo {
                host: "vst3".to_string(),
                manufacturer: Some("Xfer".to_string()),
            },
        );
        plugins.insert(
            "ValhallaShimmer".to_string(),
            PluginInfo {
                host: "vst3".to_string(),
                manufacturer: Some("Valhalla DSP".to_string()),
            },
        );
        SetMeta {
            tempo: Some("128".to_string()),
            time_signature: Some("4/4".to_string()),
            root_note: Some("F".to_string()),
            scale: Some("Minor".to_string()),
            tracks_count: Some(5),
            scenes_count: Some(8),
            daw_version: Some("12.1".to_string()),
            sample_paths: None,
            structure: Some(SetStructure {
                tracks: vec![
                    track(1, TrackKind::Audio, "Kick", &["EQ Eight", "Compressor"]),
                    track(2, TrackKind::Audio, "Snare", &["EQ Eight"]),
                    track(3, TrackKind::Midi, "Sub Bass", &["Serum", "Saturator"]),
                    track(
                        4,
                        TrackKind::Midi,
                        "Lead Arp",
                        &["Serum", "ValhallaShimmer"],
                    ),
                    track(5, TrackKind::Master, "Master", &["Limiter"]),
                ],
                clips: Some(ClipCounts {
                    audio: 24,
                    midi: 18,
                }),
                scenes: Some(8),
                plugins: Some(plugins),
                truncated: Some(false),
            }),
            blob_digests: None,
        }
    }

    fn ambient_set() -> SetMeta {
        SetMeta {
            tempo: Some("84".to_string()),
            time_signature: Some("3/4".to_string()),
            root_note: Some("C".to_string()),
            scale: Some("Major".to_string()),
            tracks_count: Some(4),
            scenes_count: Some(4),
            daw_version: Some("12.1".to_string()),
            sample_paths: None,
            structure: Some(SetStructure {
                tracks: vec![
                    track(10, TrackKind::Audio, "Field Rec", &["Utility"]),
                    track(11, TrackKind::Midi, "Felt Piano", &["Kontakt", "Reverb"]),
                    track(12, TrackKind::Midi, "Cello Swell", &["Spitfire"]),
                    track(13, TrackKind::Master, "Master", &["Glue Compressor"]),
                ],
                clips: Some(ClipCounts { audio: 3, midi: 4 }),
                scenes: Some(4),
                plugins: None,
                truncated: Some(false),
            }),
            blob_digests: None,
        }
    }

    #[test]
    fn identical_and_slightly_edited_sets_score_above_threshold() {
        let a = house_set();
        assert!((structural_similarity(&a, &a) - 1.0).abs() < 1e-5);

        let mut edited = a.clone();
        edited.tempo = Some("129.0".to_string());
        if let Some(structure) = &mut edited.structure {
            structure.tracks[2].name = "Heavy Sub".to_string();
            structure
                .tracks
                .push(track(6, TrackKind::Audio, "HiHat", &["Auto Filter"]));
            structure.clips = Some(ClipCounts {
                audio: 26,
                midi: 19,
            });
        }
        let sim = structural_similarity(&a, &edited);
        assert!(
            sim > 0.85,
            "minor edit during rename should remain high confidence: {sim}"
        );
    }

    #[test]
    fn unrelated_sets_score_far_below_threshold() {
        let sim = structural_similarity(&house_set(), &ambient_set());
        assert!(sim < 0.25, "unrelated sets should score low: {sim}");

        // Even two unrelated sets sharing default 120 BPM and 4/4 stay well below threshold.
        let mut a = house_set();
        let mut b = ambient_set();
        a.tempo = Some("120".to_string());
        b.tempo = Some("120".to_string());
        a.time_signature = Some("4/4".to_string());
        b.time_signature = Some("4/4".to_string());
        a.root_note = None;
        a.scale = None;
        b.root_note = None;
        b.scale = None;
        let same_defaults = structural_similarity(&a, &b);
        assert!(
            same_defaults < SIMILARITY_THRESHOLD,
            "shared default tempo/time sig alone must not trigger: {same_defaults}"
        );
    }

    #[test]
    fn empty_or_sparse_default_metadata_never_triggers() {
        assert_eq!(
            structural_similarity(&SetMeta::default(), &SetMeta::default()),
            0.0
        );
        let sparse = SetMeta {
            tempo: Some("120".to_string()),
            time_signature: Some("4/4".to_string()),
            ..SetMeta::default()
        };
        let sim = structural_similarity(&sparse, &sparse);
        assert!(
            sim < SIMILARITY_THRESHOLD,
            "tempo + time sig alone should stay below threshold: {sim}"
        );
    }

    #[test]
    fn tracker_proposes_expires_and_respects_accept_and_decline() {
        let repo = PathBuf::from("/projects/Song Project");
        let old_file = repo.join("Song.als");
        let new_file = repo.join("Song Final.als");
        let mut tracker = RenameTracker::new();

        tracker.record_vanished(
            repo.clone(),
            "set1".to_string(),
            old_file.clone(),
            house_set(),
            1_000,
        );

        // Old file still on disk -> never proposes.
        assert_eq!(
            tracker.match_new_set(&repo, &new_file, &house_set(), 2_000, |_| true),
            MatchOutcome::NoMatch
        );

        // Re-record vanished, now old file is absent -> proposes cleanly.
        tracker.record_vanished(
            repo.clone(),
            "set1".to_string(),
            old_file.clone(),
            house_set(),
            3_000,
        );
        let outcome = tracker.match_new_set(&repo, &new_file, &house_set(), 4_000, |_| false);
        let MatchOutcome::Proposed(proposal) = outcome else {
            panic!("expected proposal, got {outcome:?}");
        };
        assert_eq!(proposal.old_set_id, "set1");
        assert_eq!(proposal.old_file, old_file);
        assert_eq!(proposal.new_file, new_file);
        assert!(proposal.confidence >= 0.99);

        // Second match while pending holds without re-proposing.
        assert_eq!(
            tracker.match_new_set(&repo, &new_file, &house_set(), 5_000, |_| false),
            MatchOutcome::AlreadyPending
        );

        // Declining clears the proposal and blocks re-proposing the same pair.
        assert!(tracker.decline(&repo, "set1", &new_file));
        assert!(tracker.pending_proposals().is_empty());
        assert_eq!(
            tracker.match_new_set(&repo, &new_file, &house_set(), 6_000, |_| false),
            MatchOutcome::NoMatch
        );

        // A different filename can still match while within the window, then be accepted.
        let other = repo.join("Song Master.als");
        assert!(matches!(
            tracker.match_new_set(&repo, &other, &house_set(), 7_000, |_| false),
            MatchOutcome::Proposed(_)
        ));
        assert!(tracker.accept(&repo, "set1", &other).is_some());
        assert!(tracker.pending_proposals().is_empty());

        // Vanished entry expires after RENAME_WINDOW_MS.
        tracker.record_vanished(
            repo.clone(),
            "set2".to_string(),
            repo.join("Old.als"),
            house_set(),
            10_000,
        );
        assert_eq!(
            tracker.match_new_set(
                &repo,
                &repo.join("Late.als"),
                &house_set(),
                10_000 + RENAME_WINDOW_MS + 1,
                |_| false
            ),
            MatchOutcome::NoMatch
        );
    }
}
