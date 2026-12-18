//! Natural-language diff clauses and summary lines derived from `DiffSummary` and `SetMeta`.

use std::collections::{HashMap, HashSet};

use serde::{Deserialize, Serialize};

use super::{DiffSummary, key_of};
use crate::meta::{SetMeta, StructureTrack, TrackKind};

/// The most clauses `summary_clauses` names before folding the rest into `and N more`.
const SUMMARY_ITEMS: usize = 5;

/// `+3 tracks`, `−1 track`: a signed count and its noun, the way the web's save chips word one.
pub(super) fn signed(count: i64, noun: &str) -> String {
    let (sign, count) = if count < 0 {
        ('\u{2212}', -count)
    } else {
        ('+', count)
    };
    format!("{sign}{count} {noun}{}", if count == 1 { "" } else { "s" })
}

/// The "no value" the web's chips write on the side of a transition that has none.
const ABSENT: &str = "\u{2014}";

/// One part of a suggested message. `kind` says what the text is about, so a panel can group or switch off a
/// kind without reading the words.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Clause {
    pub kind: ClauseKind,
    pub text: String,
}

impl Clause {
    fn new(kind: ClauseKind, text: impl Into<String>) -> Self {
        Clause {
            kind,
            text: text.into(),
        }
    }
}

/// What a [`Clause`] is about. The first ten read as the web's save chips do (`DiffChipKind` in
/// `packages/session-diff`), by the same names.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum ClauseKind {
    /// `+2 tracks`, `−1 track`.
    Tracks,
    /// `Old → New`.
    Rename,
    /// `+EQ Eight on Bass`, `−Reverb on Vox`, or `N device changes` for the ones past the first three.
    Devices,
    Tempo,
    TimeSignature,
    Key,
    /// `+3 audio clips`.
    Clips,
    /// `+2 scenes`.
    Scenes,
    /// `+1 sample`: sample files the set references, by path.
    Samples,
    /// `12.4 → 12.5`.
    DawVersion,
    /// `~Locators`: a part of the set that is not a track.
    Section,
    /// `Replaced sample kick.wav`: the file under `Samples/` changed and the set did not.
    SampleBytes,
    /// `and 3 more`: what the cap left out.
    More,
    /// `Initial commit`: the first commit of a branch, which has no earlier save to compare with.
    Initial,
}

/// The words of the first commit of a branch.
pub const INITIAL_COMMIT: &str = "Initial commit";

/// The suggested message of a branch's first commit, as one clause: with no head there is no change to word, and the
/// panel and `dit commit` both suggest this.
pub fn initial_clauses() -> Vec<Clause> {
    vec![Clause::new(ClauseKind::Initial, INITIAL_COMMIT)]
}

/// A value a set carries once, that a diff reports as `from → to`: the one table of which meta field it is, what
/// `DiffSummary::scalars` calls it and how a clause words it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum Scalar {
    Tempo,
    TimeSignature,
    Key,
    Scenes,
    DawVersion,
}

impl Scalar {
    /// In the order a diff lists them.
    pub(super) const ALL: [Scalar; 5] = [
        Scalar::Tempo,
        Scalar::TimeSignature,
        Scalar::Key,
        Scalar::Scenes,
        Scalar::DawVersion,
    ];

    /// The name `ScalarChange::field` carries, using `daw_label` for [`Scalar::DawVersion`].
    pub(super) fn field_for(self, daw_label: &str) -> &str {
        match self {
            Scalar::Tempo => "tempo",
            Scalar::TimeSignature => "time signature",
            Scalar::Key => "key",
            Scalar::Scenes => "scenes",
            Scalar::DawVersion => daw_label,
        }
    }

    pub(super) fn named_for(field: &str, daw_label: &str) -> Option<Scalar> {
        Scalar::ALL
            .into_iter()
            .find(|scalar| scalar.field_for(daw_label) == field)
            .or_else(|| {
                // Recognize standard version field names across DAWs when serialized without a Daw handle.
                (field == "DAW" || field == "Live").then_some(Scalar::DawVersion)
            })
    }

    pub(super) fn read(self, meta: &SetMeta) -> Option<String> {
        match self {
            Scalar::Tempo => meta.tempo.clone(),
            Scalar::TimeSignature => meta.time_signature.clone(),
            Scalar::Key => key_of(meta),
            Scalar::Scenes => meta.scenes_count.map(|count| count.to_string()),
            Scalar::DawVersion => meta.daw_version.clone(),
        }
    }

    /// Whether two readings are the same value. A tempo is a number, so `126` and `126.0` are the same tempo.
    pub(super) fn same(self, a: &Option<String>, b: &Option<String>) -> bool {
        if self == Scalar::Tempo
            && let (Some(a), Some(b)) = (a, b)
            && let (Ok(a), Ok(b)) = (a.parse::<f64>(), b.parse::<f64>())
        {
            return a == b;
        }
        a == b
    }

    /// How the clause writes a value: a tempo as the number it is (`124`, not `124.0`).
    fn write(self, value: &str) -> String {
        match self {
            Scalar::Tempo => value
                .parse::<f64>()
                .ok()
                .filter(|tempo| tempo.is_finite())
                .map_or_else(|| value.to_owned(), |tempo| tempo.to_string()),
            _ => value.to_owned(),
        }
    }

    /// The clause for a change to `to`, or none when there is nothing to say: a value that went away is not
    /// worded (as the web's chips leave it), and scenes are a count that needs both sides.
    pub(super) fn clause(self, from: Option<&str>, to: &str) -> Option<Clause> {
        let (was, now) = (
            from.map_or_else(|| ABSENT.to_owned(), |from| self.write(from)),
            self.write(to),
        );
        let transition = format!("{was} \u{2192} {now}");
        Some(match self {
            Scalar::Tempo => Clause::new(ClauseKind::Tempo, format!("tempo {transition}")),
            Scalar::TimeSignature => {
                Clause::new(ClauseKind::TimeSignature, format!("time sig {transition}"))
            }
            Scalar::Key => Clause::new(ClauseKind::Key, format!("key {transition}")),
            Scalar::Scenes => {
                let (from, to) = (from?.parse::<i64>().ok()?, to.parse::<i64>().ok()?);
                Clause::new(ClauseKind::Scenes, signed(to - from, "scene"))
            }
            Scalar::DawVersion => Clause::new(ClauseKind::DawVersion, transition),
        })
    }
}

/// The most device changes `summary_clauses` spells out one by one before summing the rest.
const DEVICE_CLAUSES: usize = 3;

/// What the metas say about tracks the digests do not: which were renamed and which gained or lost devices.
#[derive(Default)]
struct TrackMoves {
    renames: Vec<Clause>,
    devices: Vec<Clause>,
}

/// Counts occurrences of each device name on a track chain.
pub(super) fn device_counts(devices: &[String]) -> HashMap<&str, usize> {
    let mut counts = HashMap::with_capacity(devices.len());
    for device in devices {
        *counts.entry(device.as_str()).or_insert(0) += 1;
    }
    counts
}

/// Canonical name key for recognizing DAW auto-numbered track prefixes
/// (such as Ableton's leading `#` / default track numbers and return letters)
/// that shift whenever an earlier track is added, removed or reordered.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
enum TrackNameKey<'a> {
    Literal(&'a str),
    Numbered(&'a str),
    ReturnLettered(&'a str),
}

/// 1-based position of each track in its numbering sequence: regular tracks
/// (audio, midi, group, other) share one 1-based counter, return tracks have
/// their own 1-based letter counter, and master has no number (0).
pub(crate) fn track_positions(tracks: &[StructureTrack]) -> Vec<usize> {
    let mut track_num = 0;
    let mut return_num = 0;
    tracks
        .iter()
        .map(|track| match track.kind {
            TrackKind::Return => {
                return_num += 1;
                return_num
            }
            TrackKind::Master => 0,
            _ => {
                track_num += 1;
                track_num
            }
        })
        .collect()
}

/// Splits off an auto-numbered prefix when a track's name starts with its own
/// 1-based track number (including zero-padded forms like `03 Kick` from `##`)
/// or, for return tracks, its 1-based letter (`A..Z`) followed by a separator
/// or end of name.
fn track_name_key(track: &StructureTrack, pos: usize) -> TrackNameKey<'_> {
    let name = track.name.as_str();
    match track.kind {
        TrackKind::Return => {
            if (1..=26).contains(&pos) {
                let letter = (b'A' + (pos - 1) as u8) as char;
                if let Some(rest) = name.strip_prefix(letter)
                    && (rest.is_empty() || rest.starts_with([' ', '-']))
                {
                    return TrackNameKey::ReturnLettered(rest);
                }
            }
            TrackNameKey::Literal(name)
        }
        TrackKind::Master => TrackNameKey::Literal(name),
        _ => {
            let digits_end = name
                .bytes()
                .take_while(|byte| byte.is_ascii_digit())
                .count();
            if digits_end > 0 && name[..digits_end].parse::<usize>().ok() == Some(pos) {
                TrackNameKey::Numbered(&name[digits_end..])
            } else {
                TrackNameKey::Literal(name)
            }
        }
    }
}

/// True when two paired track names differ solely because the track's 1-based
/// position shifted and the DAW updated its leading auto-number prefix.
pub(crate) fn is_track_renumber(
    earlier: &StructureTrack,
    earlier_pos: usize,
    current: &StructureTrack,
    current_pos: usize,
) -> bool {
    earlier.name != current.name
        && earlier_pos != current_pos
        && match (
            track_name_key(earlier, earlier_pos),
            track_name_key(current, current_pos),
        ) {
            (TrackNameKey::Numbered(a), TrackNameKey::Numbered(b)) => a == b,
            (TrackNameKey::ReturnLettered(a), TrackNameKey::ReturnLettered(b)) => a == b,
            _ => false,
        }
}

/// Pairs each track of `after` with its track in `before`: by the DAW's track id when both have one, else by
/// name occurrence order (exact name first, then auto-numbered canonical key) so duplicate track names pair
/// 1-to-1 rather than colliding. A pair with another name is a rename unless only its DAW track number
/// shifted; a pair with other devices names the devices it gained and lost using multiset counts.
/// Past `DEVICE_CLAUSES` the rest of the device changes are one clause.
fn track_moves(before: &SetMeta, after: &SetMeta, daw: Option<&dyn crate::Daw>) -> TrackMoves {
    let (Some(was), Some(now)) = (&before.structure, &after.structure) else {
        return TrackMoves::default();
    };
    let was_pos = track_positions(&was.tracks);
    let now_pos = track_positions(&now.tracks);
    let mut used_before = vec![false; was.tracks.len()];
    let mut matched: Vec<Option<usize>> = vec![None; now.tracks.len()];

    // First pass: pair tracks with matching explicit DAW ids.
    for (now_idx, track) in now.tracks.iter().enumerate() {
        let Some(track_id) = track.id else {
            continue;
        };
        if let Some((was_idx, _)) = was
            .tracks
            .iter()
            .enumerate()
            .find(|(idx, earlier)| !used_before[*idx] && earlier.id == Some(track_id))
        {
            used_before[was_idx] = true;
            matched[now_idx] = Some(was_idx);
        }
    }

    // Second pass: pair remaining tracks by exact name occurrence without crossing distinct ids.
    for (now_idx, track) in now.tracks.iter().enumerate() {
        if matched[now_idx].is_some() {
            continue;
        }
        if let Some((was_idx, _)) = was.tracks.iter().enumerate().find(|(idx, earlier)| {
            !used_before[*idx]
                && earlier.name == track.name
                && (earlier.id.is_none() || track.id.is_none() || earlier.id == track.id)
        }) {
            used_before[was_idx] = true;
            matched[now_idx] = Some(was_idx);
        }
    }

    // Third pass: pair remaining auto-numbered tracks whose leading number shifted.
    for (now_idx, track) in now.tracks.iter().enumerate() {
        if matched[now_idx].is_some() {
            continue;
        }
        let key = track_name_key(track, now_pos[now_idx]);
        if matches!(key, TrackNameKey::Literal(_)) {
            continue;
        }
        if let Some((was_idx, _)) = was.tracks.iter().enumerate().find(|(idx, earlier)| {
            !used_before[*idx]
                && earlier.kind == track.kind
                && track_name_key(earlier, was_pos[*idx]) == key
                && (earlier.id.is_none() || track.id.is_none() || earlier.id == track.id)
        }) {
            used_before[was_idx] = true;
            matched[now_idx] = Some(was_idx);
        }
    }

    let mut moves = TrackMoves::default();
    let mut device_changes = 0;
    for (now_idx, track) in now.tracks.iter().enumerate() {
        let Some(was_idx) = matched[now_idx] else {
            continue;
        };
        let earlier = &was.tracks[was_idx];
        if earlier.name != track.name
            && !daw.map_or_else(
                || is_track_renumber(earlier, was_pos[was_idx], track, now_pos[now_idx]),
                |d| d.is_track_renumber(earlier, was_pos[was_idx], track, now_pos[now_idx]),
            )
        {
            moves.renames.push(Clause::new(
                ClauseKind::Rename,
                format!("{} \u{2192} {}", earlier.name, track.name),
            ));
        }
        let mut had = device_counts(&earlier.devices);
        let mut added = Vec::new();
        for device in &track.devices {
            if let Some(count) = had.get_mut(device.as_str())
                && *count > 0
            {
                *count -= 1;
            } else {
                added.push(format!("+{device} on {}", track.name));
            }
        }
        let mut has = device_counts(&track.devices);
        let mut removed = Vec::new();
        for device in &earlier.devices {
            if let Some(count) = has.get_mut(device.as_str())
                && *count > 0
            {
                *count -= 1;
            } else {
                removed.push(format!("\u{2212}{device} on {}", track.name));
            }
        }
        for text in added.into_iter().chain(removed) {
            if moves.devices.len() < DEVICE_CLAUSES {
                moves.devices.push(Clause::new(ClauseKind::Devices, text));
            } else {
                device_changes += 1;
            }
        }
    }
    if device_changes > 0 {
        let plural = if device_changes == 1 { "" } else { "s" };
        moves.devices.push(Clause::new(
            ClauseKind::Devices,
            format!("{device_changes} device change{plural}"),
        ));
    }
    moves
}

/// The audio and MIDI clip counts that moved, as `+3 audio clips`.
fn clip_clauses(before: &SetMeta, after: &SetMeta) -> Vec<Clause> {
    let (Some(was), Some(now)) = (
        before.structure.as_ref().and_then(|s| s.clips),
        after.structure.as_ref().and_then(|s| s.clips),
    ) else {
        return Vec::new();
    };
    [
        ("audio clip", was.audio, now.audio),
        ("midi clip", was.midi, now.midi),
    ]
    .into_iter()
    .filter(|(_, was, now)| was != now)
    .map(|(noun, was, now)| Clause::new(ClauseKind::Clips, signed(now - was, noun)))
    .collect()
}

/// The sample files the set references that it did not, and the other way round, as `+1 sample`.
fn sample_clauses(before: &SetMeta, after: &SetMeta) -> Vec<Clause> {
    let paths = |meta: &SetMeta| -> HashSet<String> {
        meta.sample_paths.iter().flatten().cloned().collect()
    };
    let (was, now) = (paths(before), paths(after));
    [
        now.difference(&was).count() as i64,
        -(was.difference(&now).count() as i64),
    ]
    .into_iter()
    .filter(|count| *count != 0)
    .map(|count| Clause::new(ClauseKind::Samples, signed(count, "sample")))
    .collect()
}

/// The parts of a suggested commit message, in the order they read: tracks added and removed, renames, devices
/// gained and lost, non-track sections whose content changed, then the set's tempo, time signature, key, scenes and
/// DAW version, its clip counts, the sample files it references, and the sample files whose bytes changed. The
/// words are the web's save chips' (`diffSaves` in `packages/session-diff`) except where the web says nothing: a
/// replaced sample is `Replaced sample <file>`. Per-track internal edits are omitted here so multi-track sessions
/// never turn into a list of track names. Past five clauses the first five stay and the rest are one `and N more`.
///
/// The metas add what the trees cannot: renames and devices (tracks are paired by the DAW's id, so a track renamed
/// and edited at once is still one track) and clip and sample counts.
pub fn summary_clauses(
    diff: &DiffSummary,
    before: Option<&SetMeta>,
    after: Option<&SetMeta>,
) -> Vec<Clause> {
    summary_clauses_inner(None, diff, before, after)
}

/// Like [`summary_clauses`], delegating DAW-specific track renumber rules and version labels to `daw`.
pub fn summary_clauses_for_daw(
    daw: &dyn crate::Daw,
    diff: &DiffSummary,
    before: Option<&SetMeta>,
    after: Option<&SetMeta>,
) -> Vec<Clause> {
    summary_clauses_inner(Some(daw), diff, before, after)
}

fn summary_clauses_inner(
    daw: Option<&dyn crate::Daw>,
    diff: &DiffSummary,
    before: Option<&SetMeta>,
    after: Option<&SetMeta>,
) -> Vec<Clause> {
    let daw_label = daw.map_or("DAW", crate::Daw::version_label);
    let mut clauses = Vec::new();
    for (names, sign) in [(&diff.tracks_added, 1), (&diff.tracks_removed, -1)] {
        if !names.is_empty() {
            let count = names.len() as i64 * sign;
            clauses.push(Clause::new(ClauseKind::Tracks, signed(count, "track")));
        }
    }
    let metas = before.zip(after);
    let moves = metas.map_or_else(TrackMoves::default, |(before, after)| {
        track_moves(before, after, daw)
    });
    clauses.extend(moves.renames);
    clauses.extend(moves.devices);
    clauses.extend(
        diff.sections_changed
            .iter()
            .map(|tag| Clause::new(ClauseKind::Section, format!("~{tag}"))),
    );
    clauses.extend(diff.scalars.iter().filter_map(|change| {
        Scalar::named_for(&change.field, daw_label)?
            .clause(change.from.as_deref(), change.to.as_deref()?)
    }));
    if let Some((before, after)) = metas {
        clauses.extend(clip_clauses(before, after));
        clauses.extend(sample_clauses(before, after));
    }
    clauses.extend(
        diff.samples_replaced
            .iter()
            .map(|name| Clause::new(ClauseKind::SampleBytes, format!("Replaced sample {name}"))),
    );
    if clauses.len() > SUMMARY_ITEMS {
        let left_out = clauses.len() - SUMMARY_ITEMS;
        clauses.truncate(SUMMARY_ITEMS);
        clauses.push(Clause::new(
            ClauseKind::More,
            format!("and {left_out} more"),
        ));
    }
    clauses
}

/// [`summary_clauses`] as one line for a commit message: the clauses joined with `, `, or `Edited N tracks` when
/// only track contents changed with no structural clauses, or `no changes`.
pub fn summary_line(
    diff: &DiffSummary,
    before: Option<&SetMeta>,
    after: Option<&SetMeta>,
) -> String {
    format_summary_line(diff, summary_clauses(diff, before, after))
}

/// Like [`summary_line`], using DAW-owned rules from `daw`.
pub fn summary_line_for_daw(
    daw: &dyn crate::Daw,
    diff: &DiffSummary,
    before: Option<&SetMeta>,
    after: Option<&SetMeta>,
) -> String {
    format_summary_line(diff, summary_clauses_for_daw(daw, diff, before, after))
}

fn format_summary_line(diff: &DiffSummary, clauses: Vec<Clause>) -> String {
    if clauses.is_empty() {
        let count = diff.tracks_changed.len();
        if count > 0 {
            let plural = if count == 1 { "" } else { "s" };
            return format!("Edited {count} track{plural}");
        }
        return "no changes".to_owned();
    }
    clauses
        .iter()
        .map(|clause| clause.text.as_str())
        .collect::<Vec<_>>()
        .join(", ")
}
