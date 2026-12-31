//! The arrangement map of one save: where its clips and locators sit on the
//! timeline, for drawing an overview of a set that has no audio.
//!
//! Compiles without the `store` feature so `dit.wasm` can run it over an
//! in-memory pack. Reads only the `Tree` object and its `LeafKind::Text`
//! leaves; `LeafKind::Blob` leaves are never fetched.

use serde::{Deserialize, Serialize};

use crate::daw::Daw;
use crate::materialise::MaterialiseError;
use crate::meta::{SetMeta, TrackKind};
use crate::store::{ObjectId, ObjectRead, read_leaf, read_tree_object};
use crate::tree::LeafKind;

/// Maximum clips in one [`Arrangement`], over all its tracks.
pub const MAX_ARRANGEMENT_CLIPS: usize = 8192;

/// Maximum locators in one [`Arrangement`].
pub const MAX_ARRANGEMENT_LOCATORS: usize = 256;

/// Maximum characters kept of a track, clip or locator name.
pub const MAX_ARRANGEMENT_NAME_CHARS: usize = 128;

/// One save's arrangement. Times are absolute arrangement beats.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Arrangement {
    /// The end of the last arrangement clip; 0 with none.
    pub length_beats: f64,
    /// From the set's time signature; 4 when it has none.
    pub beats_per_bar: f64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub time_signature: Option<String>,
    /// As [`SetMeta::tempo`] writes it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tempo: Option<String>,
    /// The tempo is automated, so no exact duration follows from `tempo`.
    pub tempo_changes: bool,
    /// Sorted by beat.
    pub locators: Vec<ArrangementLocator>,
    /// Every track, in set order.
    pub tracks: Vec<ArrangementTrack>,
    /// Something was cut to fit the caps. `length_beats` still covers it.
    pub truncated: bool,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ArrangementLocator {
    pub beat: f64,
    pub name: String,
}

/// One track, with the same `id`, `kind`, `color` and `group_id` as its
/// [`crate::StructureTrack`].
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ArrangementTrack {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub id: Option<i64>,
    pub name: String,
    pub kind: TrackKind,
    /// `#rrggbb`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub color: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub group_id: Option<i64>,
    /// Sorted by start.
    pub clips: Vec<ArrangementClip>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ArrangementClip {
    pub start: f64,
    pub end: f64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub name: Option<String>,
    /// `#rrggbb`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub color: Option<String>,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub muted: bool,
}

/// Reads the [`Arrangement`] of the save whose tree is at `tree`.
///
/// Stored Text leaves are masked, and a DAW may mask track names (Ableton
/// does), so `meta`, the save's own, supplies them by track id. Without it a
/// masked name is left as the DAW module found it, which may be empty.
pub fn arrangement(
    objects: &impl ObjectRead,
    daw: &dyn Daw,
    tree: ObjectId,
    meta: Option<&SetMeta>,
) -> Result<Arrangement, MaterialiseError> {
    let tree = read_tree_object(objects, &tree)?;
    let mut doc = Vec::new();
    for leaf in tree.parts.iter().flat_map(|part| &part.leaves) {
        if leaf.kind == LeafKind::Text {
            doc.extend_from_slice(&read_leaf(objects, &leaf.object)?);
        }
    }
    let mut arrangement = daw.arrangement(&doc)?;

    if let Some(structure) = meta.and_then(|meta| meta.structure.as_ref()) {
        for track in &mut arrangement.tracks {
            if let Some(known) = structure
                .tracks
                .iter()
                .find(|known| track.id.is_some() && known.id == track.id)
            {
                track.name.clone_from(&known.name);
            }
        }
    }
    cap(&mut arrangement);
    Ok(arrangement)
}

fn cap(arrangement: &mut Arrangement) {
    let mut cut = false;
    let mut name = |name: &mut String| {
        if let Some((at, _)) = name.char_indices().nth(MAX_ARRANGEMENT_NAME_CHARS) {
            name.truncate(at);
            cut = true;
        }
    };
    let mut room = MAX_ARRANGEMENT_CLIPS;
    let mut dropped = false;
    for track in &mut arrangement.tracks {
        name(&mut track.name);
        dropped |= track.clips.len() > room;
        track.clips.truncate(room);
        room -= track.clips.len();
        for clip in &mut track.clips {
            if let Some(clip_name) = &mut clip.name {
                name(clip_name);
            }
        }
    }
    dropped |= arrangement.locators.len() > MAX_ARRANGEMENT_LOCATORS;
    arrangement.locators.truncate(MAX_ARRANGEMENT_LOCATORS);
    for locator in &mut arrangement.locators {
        name(&mut locator.name);
    }
    arrangement.truncated |= cut | dropped;
}
