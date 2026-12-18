//! Structured, DAW-assisted deep diff between two saves' trees and metadata.
//!
//! Compiles without the `store` feature so `dit.wasm` can run it over an
//! in-memory pack. Reads ONLY `Tree` objects and `LeafKind::Text` leaves;
//! `LeafKind::Blob` leaves are substituted with `blob:<object-id>` markers and
//! are never fetched from the object store.

use std::collections::{HashMap, HashSet};

mod blobs;
#[cfg(test)]
mod tests;

pub(crate) use blobs::part_diff_bytes_with_digests;
use blobs::parts_equal_via_digests;
#[cfg(feature = "store")]
pub(crate) use blobs::{part_diff_bytes_paired, parts_effectively_equal, trees_effectively_equal};

use serde::{Deserialize, Serialize};

use crate::daw::{Daw, PartDiffContext};
use crate::diff::{
    PartKey, find_track, group_path, keyed, section_name, track_name, track_positions,
};
use crate::meta::{SetMeta, TrackKind};
use crate::store::{ObjectId, ObjectRead, PartEntry, StoreError, read_leaf, read_tree_object};
use crate::tree::{LeafKind, PartKind};

/// Maximum changed/added/removed tracks included in one [`DeepDiff`].
pub const MAX_DEEP_TRACKS: usize = 256;

/// Maximum changed/added/removed sections included in one [`DeepDiff`].
pub const MAX_DEEP_SECTIONS: usize = 64;

/// Maximum device diffs kept per track or section.
pub const MAX_DEEP_DEVICES_PER_PART: usize = 64;

/// Maximum named parameter changes kept per device before counting the rest in `more_params_count`.
pub const MAX_DEEP_PARAMS_PER_DEVICE: usize = 16;

/// Maximum clip diffs kept per track.
pub const MAX_DEEP_CLIPS_PER_TRACK: usize = 128;

/// Maximum automation target diffs kept per track or section.
pub const MAX_DEEP_AUTOMATION_PER_PART: usize = 64;

/// Lifecycle status of a track, device, clip, automation target, or section in a deep diff.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum DeepChangeStatus {
    Added,
    Removed,
    Changed,
}

/// Before/after transition for a single scalar property.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct DeepValueChange<T> {
    pub from: Option<T>,
    pub to: Option<T>,
}

/// Kind of a clip inside a [`DeepClipDiff`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum DeepClipKind {
    Audio,
    Midi,
}

/// Structured deep diff between two saves, matching the camelCase JSON contract.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct DeepDiff {
    pub tracks: Vec<DeepTrackDiff>,
    pub sections: Vec<DeepSectionDiff>,
    pub samples_replaced: Vec<String>,
    pub truncated: bool,
}

/// Structured diff of one track.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct DeepTrackDiff {
    pub id: Option<i64>,
    pub name: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub previous_name: Option<String>,
    pub kind: TrackKind,
    pub status: DeepChangeStatus,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub group_path: Vec<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub mixer: Option<DeepMixerDiff>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub routing: Option<DeepRoutingDiff>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub frozen: Option<DeepValueChange<bool>>,
    pub devices: Vec<DeepDeviceDiff>,
    pub clips: Vec<DeepClipDiff>,
    pub automation: Vec<DeepAutomationDiff>,
}

/// Mixer parameter changes on a track or section.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct DeepMixerDiff {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub volume_db: Option<DeepValueChange<f64>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub pan: Option<DeepValueChange<f64>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub pan_display: Option<DeepValueChange<String>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub muted: Option<DeepValueChange<bool>>,
    pub sends: Vec<DeepSendDiff>,
}

impl DeepMixerDiff {
    pub fn is_empty(&self) -> bool {
        self.volume_db.is_none()
            && self.pan.is_none()
            && self.pan_display.is_none()
            && self.muted.is_none()
            && self.sends.is_empty()
    }
}

/// Change to one send level on a track's mixer. `None` represents `-inf dB` (off).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct DeepSendDiff {
    pub target: String,
    pub from_db: Option<f64>,
    pub to_db: Option<f64>,
}

/// Input/output routing changes on a track.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct DeepRoutingDiff {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub input: Option<DeepValueChange<String>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub output: Option<DeepValueChange<String>>,
}

impl DeepRoutingDiff {
    pub fn is_empty(&self) -> bool {
        self.input.is_none() && self.output.is_none()
    }
}

/// One changed parameter on a device.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct DeepDeviceParamDiff {
    pub name: String,
    pub from: Option<String>,
    pub to: Option<String>,
}

/// Structured diff of one device in a track or section chain.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct DeepDeviceDiff {
    pub name: String,
    pub tag: String,
    pub status: DeepChangeStatus,
    pub is_plugin: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub bypassed: Option<DeepValueChange<bool>>,
    pub params: Vec<DeepDeviceParamDiff>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub more_params_count: Option<usize>,
    pub blob_changed: bool,
    pub rack_changed: bool,
}

/// Musical note summary for a MIDI clip diff.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct DeepMidiSummary {
    pub note_count_before: usize,
    pub note_count_after: usize,
    pub min_key: Option<u8>,
    pub max_key: Option<u8>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub min_key_name: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_key_name: Option<String>,
    pub max_polyphony: usize,
}

/// Structured diff of one audio or MIDI clip.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct DeepClipDiff {
    pub kind: DeepClipKind,
    pub name: String,
    pub status: DeepChangeStatus,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub sample_name: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub bar_range: Option<[f64; 2]>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub locator: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub disabled: Option<DeepValueChange<bool>>,
    pub content_changed: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub midi_summary: Option<DeepMidiSummary>,
}

/// Structured diff of one automation envelope target.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct DeepAutomationDiff {
    pub target: String,
    pub status: DeepChangeStatus,
}

/// Structured diff of one non-track section (e.g. `MainTrack`, `MasterTrack`, `Scenes`).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct DeepSectionDiff {
    pub tag: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub display_name: Option<String>,
    pub status: DeepChangeStatus,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub mixer: Option<DeepMixerDiff>,
    pub devices: Vec<DeepDeviceDiff>,
    pub automation: Vec<DeepAutomationDiff>,
    pub details: Vec<String>,
}

/// Per-part structured diff returned by [`Daw::diff_part`].
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct DeepPartDiff {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub mixer: Option<DeepMixerDiff>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub routing: Option<DeepRoutingDiff>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub frozen: Option<DeepValueChange<bool>>,
    pub devices: Vec<DeepDeviceDiff>,
    pub clips: Vec<DeepClipDiff>,
    pub automation: Vec<DeepAutomationDiff>,
    #[serde(default)]
    pub details: Vec<String>,
}

/// Joins a part's masked `Text` leaves into one buffer, substituting each `Blob` leaf with its
/// Parses a time signature string like `"3/4"` or `"6/8"` into quarter-note beats per bar.
pub(crate) fn beats_per_bar_from_time_sig(time_sig: Option<&str>) -> Option<f64> {
    let (num, den) = time_sig?.trim().split_once('/')?;
    let num: f64 = num.trim().parse().ok()?;
    let den: f64 = den.trim().parse().ok()?;
    if num > 0.0 && den > 0.0 && num.is_finite() && den.is_finite() {
        Some(num * (4.0 / den))
    } else {
        None
    }
}

fn cap_part_diff(part: &mut DeepPartDiff, truncated: &mut bool) {
    if part.devices.len() > MAX_DEEP_DEVICES_PER_PART {
        part.devices.truncate(MAX_DEEP_DEVICES_PER_PART);
        *truncated = true;
    }
    for dev in &mut part.devices {
        if dev.params.len() > MAX_DEEP_PARAMS_PER_DEVICE {
            let extra = dev.params.len() - MAX_DEEP_PARAMS_PER_DEVICE;
            dev.params.truncate(MAX_DEEP_PARAMS_PER_DEVICE);
            dev.more_params_count = Some(dev.more_params_count.unwrap_or(0) + extra);
        }
    }
    if part.clips.len() > MAX_DEEP_CLIPS_PER_TRACK {
        part.clips.truncate(MAX_DEEP_CLIPS_PER_TRACK);
        *truncated = true;
    }
    if part.automation.len() > MAX_DEEP_AUTOMATION_PER_PART {
        part.automation.truncate(MAX_DEEP_AUTOMATION_PER_PART);
        *truncated = true;
    }
}

/// Computes a structured [`DeepDiff`] between two trees using ONLY `Tree` objects and `LeafKind::Text` leaves.
/// `LeafKind::Blob` leaves are never read from `objects` and are substituted with `blob:<object-id>` markers.
pub fn deep_diff(
    objects: &impl ObjectRead,
    daw: &dyn Daw,
    from_tree: ObjectId,
    from_meta: Option<&SetMeta>,
    to_tree: ObjectId,
    to_meta: Option<&SetMeta>,
    samples_replaced: Vec<String>,
) -> Result<DeepDiff, StoreError> {
    deep_diff_inner(
        objects,
        daw,
        from_tree,
        from_meta,
        to_tree,
        to_meta,
        samples_replaced,
        false,
    )
}

/// Store-backed [`DeepDiff`] that applies [`Daw::blob_diff_digest`] to differing `LeafKind::Blob`
/// leaves so untouched plugins with volatile runtime state are omitted.
#[cfg(feature = "store")]
pub(crate) fn deep_diff_normalized(
    objects: &impl ObjectRead,
    daw: &dyn Daw,
    from_tree: ObjectId,
    from_meta: Option<&SetMeta>,
    to_tree: ObjectId,
    to_meta: Option<&SetMeta>,
    samples_replaced: Vec<String>,
) -> Result<DeepDiff, StoreError> {
    deep_diff_inner(
        objects,
        daw,
        from_tree,
        from_meta,
        to_tree,
        to_meta,
        samples_replaced,
        true,
    )
}

#[allow(clippy::too_many_arguments)]
fn deep_diff_inner(
    objects: &impl ObjectRead,
    daw: &dyn Daw,
    from_tree: ObjectId,
    from_meta: Option<&SetMeta>,
    to_tree: ObjectId,
    to_meta: Option<&SetMeta>,
    samples_replaced: Vec<String>,
    normalize_blobs: bool,
) -> Result<DeepDiff, StoreError> {
    let a_tree = read_tree_object(objects, &from_tree)?;
    if from_tree == to_tree {
        return Ok(DeepDiff {
            tracks: Vec::new(),
            sections: Vec::new(),
            samples_replaced,
            truncated: false,
        });
    }
    let b_tree = read_tree_object(objects, &to_tree)?;

    let a_parts = keyed(&a_tree);
    let b_parts = keyed(&b_tree);
    let a_by_key: HashMap<&PartKey, (&[u8; 32], &PartEntry)> = a_parts
        .iter()
        .map(|p| (&p.key, (&p.digest, p.part)))
        .collect();
    let b_keys: HashSet<&PartKey> = b_parts.iter().map(|p| &p.key).collect();

    let return_names: Vec<String> = to_meta
        .or(from_meta)
        .and_then(|m| m.structure.as_ref())
        .map(|s| {
            s.tracks
                .iter()
                .filter(|t| t.kind == TrackKind::Return)
                .map(|t| t.name.clone())
                .collect()
        })
        .unwrap_or_default();

    let mut gap_bytes = Vec::new();
    for part in &b_tree.parts {
        if part.kind == PartKind::Gap {
            for leaf in &part.leaves {
                if leaf.kind == LeafKind::Text {
                    let bytes = read_leaf(objects, &leaf.object)?;
                    gap_bytes.extend_from_slice(&bytes);
                }
            }
        }
    }

    let part_ctx = PartDiffContext {
        return_names,
        locators: daw.extract_locators(&gap_bytes),
        beats_per_bar: beats_per_bar_from_time_sig(
            to_meta
                .or(from_meta)
                .and_then(|m| m.time_signature.as_deref()),
        ),
    };

    let a_positions = from_meta
        .and_then(|m| m.structure.as_ref())
        .map(|s| track_positions(&s.tracks));
    let b_positions = to_meta
        .and_then(|m| m.structure.as_ref())
        .map(|s| track_positions(&s.tracks));

    let mut tracks = Vec::new();
    let mut sections = Vec::new();
    let mut truncated = false;

    let a_digests = from_meta.and_then(|m| m.blob_digests.as_ref());
    let b_digests = to_meta.and_then(|m| m.blob_digests.as_ref());

    for entry in &b_parts {
        let before = a_by_key.get(&entry.key);
        let differs = before.is_none_or(|(digest, _)| *digest != &entry.digest);
        if !differs {
            continue;
        }
        if let Some((_, earlier_part)) = before
            && parts_equal_via_digests(earlier_part, a_digests, entry.part, b_digests)
        {
            continue;
        }
        #[cfg(feature = "store")]
        if normalize_blobs
            && let Some((_, earlier_part)) = before
            && parts_effectively_equal(objects, daw, earlier_part, entry.part)?
        {
            continue;
        }
        #[cfg(not(feature = "store"))]
        let _ = normalize_blobs;
        if entry.key.track {
            if tracks.len() >= MAX_DEEP_TRACKS {
                truncated = true;
                continue;
            }
            let current = find_track(entry.part, to_meta);
            let id = entry
                .part
                .id
                .as_deref()
                .and_then(|raw| raw.parse::<i64>().ok())
                .or_else(|| current.and_then(|(_, t)| t.id));
            let kind = current
                .map(|(_, t)| t.kind)
                .unwrap_or_else(|| daw.infer_track_kind(entry.part.tag.as_deref()));
            let group_path = current
                .map(|(_, t)| group_path(t, to_meta))
                .unwrap_or_default();

            match before {
                None => {
                    let after_bytes = part_diff_bytes_with_digests(objects, entry.part, b_digests)?;
                    let mut part_diff =
                        daw.diff_part(entry.part.tag.as_deref(), &[], &after_bytes, &part_ctx);
                    cap_part_diff(&mut part_diff, &mut truncated);
                    tracks.push(DeepTrackDiff {
                        id,
                        name: track_name(entry.part, to_meta),
                        previous_name: None,
                        kind,
                        status: DeepChangeStatus::Added,
                        group_path,
                        mixer: None,
                        routing: None,
                        frozen: None,
                        devices: part_diff.devices,
                        clips: part_diff.clips,
                        automation: part_diff.automation,
                    });
                }
                Some((_, earlier_part)) => {
                    let earlier = find_track(earlier_part, from_meta);
                    let previous_name = match (earlier, current) {
                        (Some((ai, et)), Some((bi, ct)))
                            if et.name != ct.name
                                && !daw.is_track_renumber(
                                    et,
                                    a_positions
                                        .as_ref()
                                        .and_then(|p| p.get(ai).copied())
                                        .unwrap_or(0),
                                    ct,
                                    b_positions
                                        .as_ref()
                                        .and_then(|p| p.get(bi).copied())
                                        .unwrap_or(0),
                                ) =>
                        {
                            Some(et.name.clone())
                        }
                        _ => None,
                    };
                    let (before_bytes, after_bytes) = {
                        #[cfg(feature = "store")]
                        if normalize_blobs && (a_digests.is_none() || b_digests.is_none()) {
                            part_diff_bytes_paired(objects, daw, earlier_part, entry.part)?
                        } else {
                            (
                                part_diff_bytes_with_digests(objects, earlier_part, a_digests)?,
                                part_diff_bytes_with_digests(objects, entry.part, b_digests)?,
                            )
                        }
                        #[cfg(not(feature = "store"))]
                        {
                            (
                                part_diff_bytes_with_digests(objects, earlier_part, a_digests)?,
                                part_diff_bytes_with_digests(objects, entry.part, b_digests)?,
                            )
                        }
                    };
                    let mut part_diff = daw.diff_part(
                        entry.part.tag.as_deref(),
                        &before_bytes,
                        &after_bytes,
                        &part_ctx,
                    );
                    cap_part_diff(&mut part_diff, &mut truncated);
                    tracks.push(DeepTrackDiff {
                        id,
                        name: track_name(entry.part, to_meta),
                        previous_name,
                        kind,
                        status: DeepChangeStatus::Changed,
                        group_path,
                        mixer: part_diff.mixer.filter(|m| !m.is_empty()),
                        routing: part_diff.routing.filter(|r| !r.is_empty()),
                        frozen: part_diff.frozen,
                        devices: part_diff.devices,
                        clips: part_diff.clips,
                        automation: part_diff.automation,
                    });
                }
            }
        } else {
            if sections.len() >= MAX_DEEP_SECTIONS {
                truncated = true;
                continue;
            }
            let (status, mut part_diff) = match before {
                None => {
                    let after_bytes = part_diff_bytes_with_digests(objects, entry.part, b_digests)?;
                    let mut diff =
                        daw.diff_part(entry.part.tag.as_deref(), &[], &after_bytes, &part_ctx);
                    diff.mixer = None;
                    (DeepChangeStatus::Added, diff)
                }
                Some((_, earlier_part)) => {
                    let (before_bytes, after_bytes) = {
                        #[cfg(feature = "store")]
                        if normalize_blobs && (a_digests.is_none() || b_digests.is_none()) {
                            part_diff_bytes_paired(objects, daw, earlier_part, entry.part)?
                        } else {
                            (
                                part_diff_bytes_with_digests(objects, earlier_part, a_digests)?,
                                part_diff_bytes_with_digests(objects, entry.part, b_digests)?,
                            )
                        }
                        #[cfg(not(feature = "store"))]
                        {
                            (
                                part_diff_bytes_with_digests(objects, earlier_part, a_digests)?,
                                part_diff_bytes_with_digests(objects, entry.part, b_digests)?,
                            )
                        }
                    };
                    let diff = daw.diff_part(
                        entry.part.tag.as_deref(),
                        &before_bytes,
                        &after_bytes,
                        &part_ctx,
                    );
                    (DeepChangeStatus::Changed, diff)
                }
            };
            cap_part_diff(&mut part_diff, &mut truncated);
            let tag = section_name(entry.part);
            let display_name = daw.section_display_name(&tag).map(str::to_owned);
            sections.push(DeepSectionDiff {
                tag,
                display_name,
                status,
                mixer: part_diff.mixer.filter(|m| !m.is_empty()),
                devices: part_diff.devices,
                automation: part_diff.automation,
                details: part_diff.details,
            });
        }
    }

    for entry in &a_parts {
        if b_keys.contains(&entry.key) {
            continue;
        }
        if entry.key.track {
            if tracks.len() >= MAX_DEEP_TRACKS {
                truncated = true;
                continue;
            }
            let found = find_track(entry.part, from_meta);
            let id = entry
                .part
                .id
                .as_deref()
                .and_then(|raw| raw.parse::<i64>().ok())
                .or_else(|| found.and_then(|(_, t)| t.id));
            let kind = found
                .map(|(_, t)| t.kind)
                .unwrap_or_else(|| daw.infer_track_kind(entry.part.tag.as_deref()));
            let group_path = found
                .map(|(_, t)| group_path(t, from_meta))
                .unwrap_or_default();
            let before_bytes = part_diff_bytes_with_digests(objects, entry.part, a_digests)?;
            let mut part_diff =
                daw.diff_part(entry.part.tag.as_deref(), &before_bytes, &[], &part_ctx);
            cap_part_diff(&mut part_diff, &mut truncated);
            tracks.push(DeepTrackDiff {
                id,
                name: track_name(entry.part, from_meta),
                previous_name: None,
                kind,
                status: DeepChangeStatus::Removed,
                group_path,
                mixer: None,
                routing: None,
                frozen: None,
                devices: part_diff.devices,
                clips: part_diff.clips,
                automation: part_diff.automation,
            });
        } else {
            if sections.len() >= MAX_DEEP_SECTIONS {
                truncated = true;
                continue;
            }
            let before_bytes = part_diff_bytes_with_digests(objects, entry.part, a_digests)?;
            let mut part_diff =
                daw.diff_part(entry.part.tag.as_deref(), &before_bytes, &[], &part_ctx);
            part_diff.mixer = None;
            cap_part_diff(&mut part_diff, &mut truncated);
            let tag = section_name(entry.part);
            let display_name = daw.section_display_name(&tag).map(str::to_owned);
            sections.push(DeepSectionDiff {
                tag,
                display_name,
                status: DeepChangeStatus::Removed,
                mixer: None,
                devices: part_diff.devices,
                automation: part_diff.automation,
                details: part_diff.details,
            });
        }
    }

    Ok(DeepDiff {
        tracks,
        sections,
        samples_replaced,
        truncated,
    })
}
