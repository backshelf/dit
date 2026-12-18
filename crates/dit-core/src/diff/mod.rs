//! What changed between two saves of a set, read from their trees and parsed
//! metadata alone: no leaf bytes are read and no XML is decoded.

use std::collections::{HashMap, HashSet};

use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

use crate::meta::{SampleRef, SetMeta, StructureTrack};
use crate::store::{PartEntry, TreeObject, encode_part};
use crate::tree::PartKind;

mod clauses;
mod detailed;
#[cfg(feature = "store")]
mod repo_diff;
#[cfg(test)]
mod tests;

use clauses::Scalar;
#[cfg(feature = "store")]
use clauses::device_counts;
pub(crate) use clauses::track_positions;
pub use clauses::{
    Clause, ClauseKind, INITIAL_COMMIT, initial_clauses, summary_clauses, summary_clauses_for_daw,
    summary_line, summary_line_for_daw,
};
pub use detailed::{DetailedDiff, SectionChange, TrackChange, TrackDetail};

/// One top-level value of the set that differs between two saves. A side that
/// lacks the value is `None`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ScalarChange {
    pub field: String,
    pub from: Option<String>,
    pub to: Option<String>,
}

/// The difference between saves `a` and `b`, as display names.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct DiffSummary {
    /// Tracks in `b` only, named from `b`.
    pub tracks_added: Vec<String>,
    /// Tracks in `a` only, named from `a`.
    pub tracks_removed: Vec<String>,
    /// Tracks in both whose part digest differs, named from `b`.
    pub tracks_changed: Vec<String>,
    /// The tag of each Section part whose digest differs or that is on one side only.
    pub sections_changed: Vec<String>,
    /// Empty unless both saves have parsed metadata.
    pub scalars: Vec<ScalarChange>,
    /// The file name of each tracked sample under `Samples/` whose bytes differ between the saves, though the
    /// set may not: filled by `Repo::diff`, which has the saves' sample objects; empty from `diff_trees`.
    #[serde(default)]
    pub samples_replaced: Vec<String>,
}

/// How a part is paired across two trees: Tracks by tag and id, Sections by
/// tag. `nth` counts the earlier parts of the same tag and id on that side, so
/// repeats (and Tracks without an id) pair by position.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub(crate) struct PartKey {
    pub(crate) track: bool,
    pub(crate) tag: Option<String>,
    pub(crate) id: Option<String>,
    pub(crate) nth: usize,
}

/// A paired part: its key, its digest and the part itself, in tree order.
pub(crate) struct Keyed<'a> {
    pub(crate) key: PartKey,
    pub(crate) digest: [u8; 32],
    pub(crate) part: &'a PartEntry,
}

pub(crate) fn keyed(tree: &TreeObject) -> Vec<Keyed<'_>> {
    let mut seen: HashMap<(bool, Option<&str>, Option<&str>), usize> = HashMap::new();
    let mut parts = Vec::new();
    for part in &tree.parts {
        let track = match part.kind {
            PartKind::Gap => continue,
            PartKind::Track => true,
            PartKind::Section => false,
        };
        let id = if track { part.id.as_deref() } else { None };
        let count = seen.entry((track, part.tag.as_deref(), id)).or_default();
        let key = PartKey {
            track,
            tag: part.tag.clone(),
            id: id.map(str::to_owned),
            nth: *count,
        };
        *count += 1;
        let mut encoded = Vec::new();
        encode_part(part, &mut encoded);
        parts.push(Keyed {
            key,
            digest: Sha256::digest(&encoded).into(),
            part,
        });
    }
    parts
}

/// A track's display name: its entry in `meta`'s structure by the part id, else
/// `<tag> <id>`, or the tag alone with no id.
pub(crate) fn track_name(part: &PartEntry, meta: Option<&SetMeta>) -> String {
    let tag = part.tag.as_deref().unwrap_or("track");
    let Some(id) = part.id.as_deref() else {
        return tag.to_owned();
    };
    let named = id.parse::<i64>().ok().and_then(|id| {
        meta?
            .structure
            .as_ref()?
            .tracks
            .iter()
            .find(|track| track.id == Some(id))
    });
    match named {
        Some(track) => track.name.clone(),
        None => format!("{tag} {id}"),
    }
}

pub(crate) fn section_name(part: &PartEntry) -> String {
    part.tag.clone().unwrap_or_else(|| "section".to_owned())
}

pub(crate) fn find_track<'a>(
    part: &PartEntry,
    meta: Option<&'a SetMeta>,
) -> Option<(usize, &'a StructureTrack)> {
    let id = part.id.as_deref()?.parse::<i64>().ok()?;
    let tracks = &meta?.structure.as_ref()?.tracks;
    tracks
        .iter()
        .enumerate()
        .find(|(_, track)| track.id == Some(id))
}

/// Walks parent `group_id` links up to the top-level group (`["SYNTHS", "Main Chords"]`), guarding against cycles.
pub(crate) fn group_path(track: &StructureTrack, meta: Option<&SetMeta>) -> Vec<String> {
    let Some(tracks) = meta.and_then(|m| m.structure.as_ref()).map(|s| &s.tracks) else {
        return Vec::new();
    };
    let mut chain = Vec::new();
    let mut seen = HashSet::new();
    let mut current = track.group_id;
    while let Some(gid) = current {
        if !seen.insert(gid) {
            break;
        }
        let Some(group) = tracks.iter().find(|candidate| candidate.id == Some(gid)) else {
            break;
        };
        chain.push(group.name.clone());
        current = group.group_id;
    }
    chain.reverse();
    chain
}

pub(super) fn key_of(meta: &SetMeta) -> Option<String> {
    let parts: Vec<&str> = [meta.root_note.as_deref(), meta.scale.as_deref()]
        .into_iter()
        .flatten()
        .filter(|part| !part.is_empty())
        .collect();
    (!parts.is_empty()).then(|| parts.join(" "))
}

fn scalars(a: &SetMeta, b: &SetMeta) -> Vec<ScalarChange> {
    scalars_for(a, b, "DAW")
}

pub(super) fn scalars_for(a: &SetMeta, b: &SetMeta, daw_label: &str) -> Vec<ScalarChange> {
    Scalar::ALL
        .into_iter()
        .filter_map(|scalar| {
            let (from, to) = (scalar.read(a), scalar.read(b));
            (!scalar.same(&from, &to)).then(|| ScalarChange {
                field: scalar.field_for(daw_label).to_owned(),
                from,
                to,
            })
        })
        .collect()
}

/// Compares two trees and their metadata. Part digests hash the encoded part,
/// whose leaves are masked, so a part whose only change was volatile values
/// digests the same. The scalars are compared only when both saves have meta.
pub fn diff_trees(
    a: &TreeObject,
    a_meta: Option<&SetMeta>,
    b: &TreeObject,
    b_meta: Option<&SetMeta>,
) -> DiffSummary {
    let a_parts = keyed(a);
    let b_parts = keyed(b);
    let a_digests: HashMap<&PartKey, &[u8; 32]> =
        a_parts.iter().map(|p| (&p.key, &p.digest)).collect();
    let b_digests: HashMap<&PartKey, &[u8; 32]> =
        b_parts.iter().map(|p| (&p.key, &p.digest)).collect();

    let mut summary = DiffSummary::default();
    for entry in &b_parts {
        let before = a_digests.get(&entry.key);
        let differs = before != Some(&&entry.digest);
        if entry.key.track {
            match before {
                None => summary.tracks_added.push(track_name(entry.part, b_meta)),
                Some(_) if differs => summary.tracks_changed.push(track_name(entry.part, b_meta)),
                Some(_) => {}
            }
        } else if differs {
            summary.sections_changed.push(section_name(entry.part));
        }
    }
    for entry in &a_parts {
        if b_digests.contains_key(&entry.key) {
            continue;
        }
        if entry.key.track {
            summary.tracks_removed.push(track_name(entry.part, a_meta));
        } else {
            summary.sections_changed.push(section_name(entry.part));
        }
    }
    if let (Some(a_meta), Some(b_meta)) = (a_meta, b_meta) {
        summary.scalars = scalars(a_meta, b_meta);
    }
    summary
}

/// The file name of each tracked sample `later` holds other bytes for than `earlier`, once each, in `later`'s
/// order. A sample `earlier` did not reference at all was added, not replaced; one it referenced untracked
/// (missing then) and `later` has bytes for counts.
pub fn replaced_samples(earlier: &[SampleRef], later: &[SampleRef]) -> Vec<String> {
    let mut names: Vec<String> = Vec::new();
    for sample in later {
        let (Some(relative), Some(object)) = (&sample.relative, &sample.object) else {
            continue;
        };
        let held = earlier
            .iter()
            .find(|held| held.relative.as_ref() == Some(relative));
        if held.is_none_or(|held| held.object.as_ref() == Some(object)) {
            continue;
        }
        let name = sample_file_name(relative);
        if !names.iter().any(|existing| existing == name) {
            names.push(name.to_owned());
        }
    }
    names
}

fn sample_file_name(relative: &str) -> &str {
    relative
        .rsplit(['/', '\\'])
        .find(|segment| !segment.is_empty())
        .unwrap_or(relative)
}

#[cfg(test)]
mod replaced_samples_tests {
    use super::*;
    use crate::meta::SampleKind;
    use crate::store::{ObjectId, ObjectKind};

    fn sample(relative: Option<&str>, content: Option<&[u8]>) -> SampleRef {
        SampleRef {
            path: relative.unwrap_or("outside.wav").to_owned(),
            kind: SampleKind::Project,
            relative: relative.map(str::to_owned),
            object: content.map(|bytes| ObjectId::of(ObjectKind::Blob, bytes)),
            size: content.map(|bytes| bytes.len() as u64),
        }
    }

    #[test]
    fn reports_changed_and_newly_tracked_samples_deduplicated_in_later_order() {
        let earlier = vec![
            sample(Some("Samples/Imported/kick.wav"), Some(b"kick-v1")),
            sample(Some("Samples/Imported/snare.wav"), None),
            sample(Some("Samples/Imported/hat.wav"), Some(b"hat-v1")),
            sample(Some("Samples\\Win\\kick.wav"), Some(b"win-v1")),
        ];
        let later = vec![
            sample(Some("Samples/Imported/hat.wav"), Some(b"hat-v1")),
            sample(Some("Samples/Imported/snare.wav"), Some(b"snare-v1")),
            sample(Some("Samples/Imported/kick.wav"), Some(b"kick-v2")),
            sample(Some("Samples\\Win\\kick.wav"), Some(b"win-v2")),
            sample(Some("Samples/Imported/new.wav"), Some(b"new-v1")),
            sample(Some("Samples/Imported/gone.wav"), None),
            sample(None, Some(b"no-rel")),
        ];
        assert_eq!(
            replaced_samples(&earlier, &later),
            vec!["snare.wav", "kick.wav"]
        );
    }
}
