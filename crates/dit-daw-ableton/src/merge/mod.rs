//! 3-way track- and section-level XML merge engine for Ableton Live `.als` documents.
//!
//! Compares parts across `(base, ours, theirs)` using masked part digests (identical to
//! `dit-core/src/diff.rs`) so volatile Live view/ID noise never causes false conflicts. Untouched
//! `ours` parts and all `LeafKind::Blob` leaves (`ProcessorState`, `ControllerState`, `Buffer`)
//! pass through byte-for-byte verbatim.

mod parity;
mod remap;
mod validate;
mod xml;

use std::collections::{BTreeMap, HashMap, HashSet};

use dit_core::{
    Daw, DawError, DeepChangeStatus, DeepTrackDiff, LeafEntry, LeafKind, MergeOutcome, MergeReport,
    ObjectId, ObjectKind, Part, PartDiffContext, PartEntry, PartKind, SetMeta, StructureTrack,
    TrackConflict, TrackKind, TrackPick, TrackSideSummary, Tree, encode_part, join, mask_tree,
};

use crate::Ableton;
use crate::xml_scan::find_bytes;

use self::parity::{
    reconcile_deleted_groups_and_routing, reconcile_scenes_parity, reconcile_sends_parity,
};
use self::remap::{
    build_remap_plan, extract_track_group_id, rewrite_incoming_part, scan_header_next_pointee_id,
    scan_parts_ids, update_next_pointee_id,
};
use self::validate::validate_merged_xml;

#[derive(Debug, Clone, PartialEq, Eq, Hash)]
struct PartKey {
    track: bool,
    tag: Option<String>,
    id: Option<String>,
    nth: usize,
}

impl PartKey {
    fn conflict_key(&self) -> String {
        if self.track {
            let tag = self.tag.as_deref().unwrap_or("Track");
            match (&self.id, self.nth) {
                (Some(id), 0) => format!("track:{tag}:{id}"),
                (None, 0) => format!("track:{tag}:0"),
                (id, nth) => format!("track:{tag}:{}:{nth}", id.as_deref().unwrap_or("none")),
            }
        } else {
            let tag = self.tag.as_deref().unwrap_or("Section");
            if self.nth == 0 {
                format!("section:{tag}")
            } else {
                format!("section:{tag}:{}", self.nth)
            }
        }
    }

    fn numeric_track_id(&self) -> Option<i64> {
        self.track
            .then_some(())
            .and_then(|()| self.id.as_deref()?.parse::<i64>().ok())
    }
}

struct IndexedPart<'a> {
    part_idx: usize,
    key: PartKey,
    digest: ObjectId,
    masked_part: &'a Part,
}

fn masked_part_digest(masked_part: &Part) -> ObjectId {
    let entry = PartEntry {
        kind: masked_part.kind,
        tag: masked_part.tag.clone(),
        id: masked_part.id.clone(),
        leaves: masked_part
            .leaves
            .iter()
            .map(|leaf| LeafEntry {
                kind: leaf.kind,
                tag: leaf.tag.clone(),
                object: ObjectId::of(ObjectKind::Blob, &leaf.bytes),
            })
            .collect(),
    };
    let mut encoded = Vec::new();
    encode_part(&entry, &mut encoded);
    ObjectId::of(ObjectKind::Blob, &encoded)
}

fn index_parts<'a>(masked_tree: &'a Tree) -> (Vec<IndexedPart<'a>>, HashMap<PartKey, usize>) {
    let mut seen: HashMap<(bool, Option<&str>, Option<&str>), usize> = HashMap::new();
    let mut list = Vec::new();
    let mut by_key = HashMap::new();
    for (part_idx, part) in masked_tree.parts.iter().enumerate() {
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
        let digest = masked_part_digest(part);
        let idx = list.len();
        by_key.insert(key.clone(), idx);
        list.push(IndexedPart {
            part_idx,
            key,
            digest,
            masked_part: part,
        });
    }
    (list, by_key)
}

fn part_diff_bytes(masked_part: &Part) -> Vec<u8> {
    let mut out = Vec::new();
    for leaf in &masked_part.leaves {
        match leaf.kind {
            LeafKind::Text => out.extend_from_slice(&leaf.bytes),
            LeafKind::Blob => {
                let id = ObjectId::of(ObjectKind::Blob, &leaf.bytes);
                out.extend_from_slice(b"blob:");
                out.extend_from_slice(id.to_string().as_bytes());
            }
        }
    }
    out
}

fn beats_per_bar_from_time_sig(time_sig: Option<&str>) -> Option<f64> {
    let (num, den) = time_sig?.trim().split_once('/')?;
    let num: f64 = num.trim().parse().ok()?;
    let den: f64 = den.trim().parse().ok()?;
    if num > 0.0 && den > 0.0 && num.is_finite() && den.is_finite() {
        Some(num * (4.0 / den))
    } else {
        None
    }
}

fn build_diff_context(tree: &Tree, meta: Option<&SetMeta>) -> PartDiffContext {
    let return_names = meta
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
    for part in &tree.parts {
        if part.kind == PartKind::Gap {
            for leaf in &part.leaves {
                if leaf.kind == LeafKind::Text {
                    gap_bytes.extend_from_slice(&leaf.bytes);
                }
            }
        }
    }

    PartDiffContext {
        return_names,
        locators: Ableton.extract_locators(&gap_bytes),
        beats_per_bar: beats_per_bar_from_time_sig(meta.and_then(|m| m.time_signature.as_deref())),
    }
}

fn infer_track_kind(tag: Option<&str>) -> TrackKind {
    match tag {
        Some("AudioTrack") => TrackKind::Audio,
        Some("MidiTrack") => TrackKind::Midi,
        Some("ReturnTrack") => TrackKind::Return,
        Some("GroupTrack") => TrackKind::Group,
        Some("MasterTrack" | "MainTrack") => TrackKind::Master,
        _ => TrackKind::Other,
    }
}

fn kind_string(kind: TrackKind, tag: Option<&str>) -> String {
    match kind {
        TrackKind::Audio => "audio".to_owned(),
        TrackKind::Midi => "midi".to_owned(),
        TrackKind::Return => "return".to_owned(),
        TrackKind::Group => "group".to_owned(),
        TrackKind::Master => "master".to_owned(),
        TrackKind::Other => match tag {
            Some("Scenes" | "PreHearTrack") => "section".to_owned(),
            _ => "other".to_owned(),
        },
    }
}

fn find_meta_track<'a>(key: &PartKey, meta: Option<&'a SetMeta>) -> Option<&'a StructureTrack> {
    let tracks = &meta?.structure.as_ref()?.tracks;
    if key.track {
        let id = key.numeric_track_id()?;
        tracks.iter().find(|t| t.id == Some(id))
    } else if matches!(key.tag.as_deref(), Some("MasterTrack" | "MainTrack")) {
        tracks.iter().find(|t| t.kind == TrackKind::Master)
    } else {
        None
    }
}

fn group_path(track: &StructureTrack, meta: Option<&SetMeta>) -> Vec<String> {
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
        let Some(group) = tracks.iter().find(|c| c.id == Some(gid)) else {
            break;
        };
        chain.push(group.name.clone());
        current = group.group_id;
    }
    chain.reverse();
    chain
}

fn part_display_name(key: &PartKey, meta: Option<&SetMeta>) -> String {
    if let Some(track) = find_meta_track(key, meta) {
        return track.name.clone();
    }
    let tag = key.tag.as_deref().unwrap_or("Track");
    if key.track
        && let Some(id) = key.id.as_deref()
    {
        return format!("{tag} {id}");
    }
    tag.to_owned()
}

fn build_side_summary(
    key: &PartKey,
    meta: Option<&SetMeta>,
    base_meta: Option<&SetMeta>,
    deleted: bool,
) -> TrackSideSummary {
    let source_meta = if deleted {
        base_meta
    } else {
        meta.or(base_meta)
    };
    let found = find_meta_track(key, source_meta);
    let kind = found
        .map(|t| t.kind)
        .unwrap_or_else(|| infer_track_kind(key.tag.as_deref()));
    TrackSideSummary {
        name: part_display_name(key, source_meta),
        kind: kind_string(kind, key.tag.as_deref()),
        devices: if deleted {
            Vec::new()
        } else {
            found.map(|t| t.devices.clone()).unwrap_or_default()
        },
        color: found.and_then(|t| t.color.clone()),
        deleted,
    }
}

fn build_side_deep_diff(
    key: &PartKey,
    base_part: Option<&Part>,
    side_part: Option<&Part>,
    base_meta: Option<&SetMeta>,
    side_meta: Option<&SetMeta>,
    ctx: &PartDiffContext,
) -> Option<DeepTrackDiff> {
    let before_bytes = base_part.map(part_diff_bytes).unwrap_or_default();
    let after_bytes = side_part.map(part_diff_bytes).unwrap_or_default();
    let part_diff = Ableton.diff_part(key.tag.as_deref(), &before_bytes, &after_bytes, ctx);

    let (status, active_meta) = match (base_part, side_part) {
        (Some(_), Some(_)) => (DeepChangeStatus::Changed, side_meta),
        (Some(_), None) => (DeepChangeStatus::Removed, base_meta),
        (None, Some(_)) => (DeepChangeStatus::Added, side_meta),
        (None, None) => return None,
    };

    let active_track = find_meta_track(key, active_meta);
    let base_track = find_meta_track(key, base_meta);
    let name = part_display_name(key, active_meta);
    let previous_name = if status == DeepChangeStatus::Changed
        && let (Some(bt), Some(st)) = (base_track, active_track)
        && bt.name != st.name
    {
        Some(bt.name.clone())
    } else {
        None
    };

    let kind = active_track
        .map(|t| t.kind)
        .unwrap_or_else(|| infer_track_kind(key.tag.as_deref()));
    let gpath = active_track
        .map(|t| group_path(t, active_meta))
        .unwrap_or_default();

    let is_changed = status == DeepChangeStatus::Changed;
    Some(DeepTrackDiff {
        id: key.numeric_track_id(),
        name,
        previous_name,
        kind,
        status,
        group_path: gpath,
        mixer: is_changed
            .then_some(part_diff.mixer)
            .flatten()
            .filter(|m| !m.is_empty()),
        routing: is_changed
            .then_some(part_diff.routing)
            .flatten()
            .filter(|r| !r.is_empty()),
        frozen: is_changed.then_some(part_diff.frozen).flatten(),
        devices: part_diff.devices,
        clips: part_diff.clips,
        automation: part_diff.automation,
    })
}

#[allow(clippy::too_many_arguments)]
fn build_conflict(
    key: &PartKey,
    base_part: Option<&Part>,
    ours_part: Option<&Part>,
    theirs_part: Option<&Part>,
    base_meta: Option<&SetMeta>,
    ours_meta: Option<&SetMeta>,
    theirs_meta: Option<&SetMeta>,
    ours_ctx: &PartDiffContext,
    theirs_ctx: &PartDiffContext,
) -> TrackConflict {
    let ours_summary = build_side_summary(key, ours_meta, base_meta, ours_part.is_none());
    let theirs_summary = build_side_summary(key, theirs_meta, base_meta, theirs_part.is_none());
    let name = if !ours_summary.deleted {
        ours_summary.name.clone()
    } else {
        theirs_summary.name.clone()
    };
    let kind = ours_summary.kind.clone();
    let ours_diff = build_side_deep_diff(key, base_part, ours_part, base_meta, ours_meta, ours_ctx);
    let theirs_diff = build_side_deep_diff(
        key,
        base_part,
        theirs_part,
        base_meta,
        theirs_meta,
        theirs_ctx,
    );

    TrackConflict {
        key: key.conflict_key(),
        track_id: key.numeric_track_id(),
        name,
        kind,
        ours: ours_summary,
        theirs: theirs_summary,
        ours_diff,
        theirs_diff,
    }
}

enum IncomingRole {
    ReplaceInPlace,
    SpliceTrack,
}

struct IncomingEntry {
    theirs_part_idx: usize,
    role: IncomingRole,
}

/// Finds the insertion index in `parts` immediately after the last contiguous member of
/// `group_id` (including nested child groups), or `None` if `group_id` is not present.
fn find_group_end_insert_idx(parts: &[Part], group_id: i64) -> Result<Option<usize>, DawError> {
    let group_str = group_id.to_string();
    let Some(group_idx) = parts.iter().position(|p| {
        p.kind == PartKind::Track
            && p.tag.as_deref() == Some("GroupTrack")
            && p.id.as_deref() == Some(group_str.as_str())
    }) else {
        return Ok(None);
    };
    let mut active_groups: HashSet<i64> = HashSet::from([group_id]);
    let mut insert_idx = group_idx + 1;
    while insert_idx < parts.len() {
        let p = &parts[insert_idx];
        if p.kind != PartKind::Track {
            break;
        }
        let member_gid = extract_track_group_id(p)?;
        if member_gid.is_some_and(|g| active_groups.contains(&g)) {
            if p.tag.as_deref() == Some("GroupTrack")
                && let Some(nested_id) = p.id.as_deref().and_then(|s| s.parse::<i64>().ok())
            {
                active_groups.insert(nested_id);
            }
            insert_idx += 1;
        } else {
            break;
        }
    }
    Ok(Some(insert_idx))
}

/// Ensures `parts` contains a closing `</Tracks>` Gap (expanding a self-closing `<Tracks />` if
/// `ours` had zero tracks), returning the index of the Gap part holding `</Tracks>`.
fn ensure_tracks_close_gap(
    parts: &mut Vec<Part>,
    part_from_theirs: &mut Vec<bool>,
) -> Result<usize, DawError> {
    if let Some(idx) = parts.iter().position(|p| {
        p.kind == PartKind::Gap
            && p.leaves
                .iter()
                .any(|l| find_bytes(&l.bytes, b"</Tracks>", 0).is_some())
    }) {
        return Ok(idx);
    }

    // Handle an empty self-closing `<Tracks />` or `<Tracks/>` in `ours`.
    for (idx, part) in parts.iter().enumerate() {
        if part.kind != PartKind::Gap {
            continue;
        }
        for (leaf_idx, leaf) in part.leaves.iter().enumerate() {
            if leaf.kind != LeafKind::Text {
                continue;
            }
            let found = find_bytes(&leaf.bytes, b"<Tracks />", 0)
                .map(|pos| (pos, 10usize))
                .or_else(|| find_bytes(&leaf.bytes, b"<Tracks/>", 0).map(|pos| (pos, 9usize)));
            if let Some((pos, len)) = found {
                let mut before_leaves = part.leaves[..leaf_idx].to_vec();
                let mut before_bytes = leaf.bytes[..pos].to_vec();
                before_bytes.extend_from_slice(b"<Tracks>\n");
                before_leaves.push(dit_core::Leaf {
                    kind: LeafKind::Text,
                    tag: leaf.tag.clone(),
                    bytes: before_bytes,
                });

                let mut after_bytes = b"</Tracks>".to_vec();
                after_bytes.extend_from_slice(&leaf.bytes[pos + len..]);
                let mut after_leaves = vec![dit_core::Leaf {
                    kind: LeafKind::Text,
                    tag: leaf.tag.clone(),
                    bytes: after_bytes,
                }];
                after_leaves.extend_from_slice(&part.leaves[leaf_idx + 1..]);

                parts[idx].leaves = before_leaves;
                parts.insert(
                    idx + 1,
                    Part {
                        kind: PartKind::Gap,
                        tag: None,
                        id: None,
                        leaves: after_leaves,
                    },
                );
                part_from_theirs.insert(idx + 1, false);
                return Ok(idx + 1);
            }
        }
    }

    Err(DawError::Malformed(
        "could not locate <Tracks> container in ours".to_owned(),
    ))
}

fn first_return_or_tracks_close_idx(parts: &[Part], tracks_close_idx: usize) -> usize {
    parts
        .iter()
        .enumerate()
        .find(|(_, p)| p.kind == PartKind::Track && p.tag.as_deref() == Some("ReturnTrack"))
        .map_or(tracks_close_idx, |(i, _)| i)
}

pub(crate) fn merge_documents(
    base: &[u8],
    ours: &[u8],
    theirs: &[u8],
    picks: &BTreeMap<String, TrackPick>,
) -> Result<MergeOutcome, DawError> {
    let base_tree = crate::split::split(base)?;
    let ours_tree = crate::split::split(ours)?;
    let theirs_tree = crate::split::split(theirs)?;

    let base_meta = crate::parse::parse(base).ok();
    let ours_meta = crate::parse::parse(ours).ok();
    let theirs_meta = crate::parse::parse(theirs).ok();

    let (base_masked, _) = mask_tree(&Ableton, &base_tree);
    let (ours_masked, _) = mask_tree(&Ableton, &ours_tree);
    let (theirs_masked, _) = mask_tree(&Ableton, &theirs_tree);

    let (base_indexed, base_by_key) = index_parts(&base_masked);
    let (ours_indexed, ours_by_key) = index_parts(&ours_masked);
    let (theirs_indexed, theirs_by_key) = index_parts(&theirs_masked);

    let ours_ctx = build_diff_context(&ours_masked, ours_meta.as_ref());
    let theirs_ctx = build_diff_context(&theirs_masked, theirs_meta.as_ref());

    let mut report = MergeReport {
        tracks_added_from_theirs: Vec::new(),
        tracks_taken_from_theirs: Vec::new(),
        tracks_removed_from_theirs: Vec::new(),
        tracks_kept_from_ours: Vec::new(),
        conflicts: Vec::new(),
    };
    let mut conflicts: Vec<TrackConflict> = Vec::new();

    let mut removed_ours_part_indices: HashSet<usize> = HashSet::new();
    let mut replaced_ours_parts: HashMap<usize, usize> = HashMap::new();
    let mut incoming_entries: Vec<IncomingEntry> = Vec::new();
    let mut kept_deleted_theirs_part_indices: HashSet<usize> = HashSet::new();

    // 1. Classify every part that existed in `base`.
    for b in &base_indexed {
        let ours_entry = ours_by_key.get(&b.key).map(|&i| &ours_indexed[i]);
        let theirs_entry = theirs_by_key.get(&b.key).map(|&i| &theirs_indexed[i]);

        match (ours_entry, theirs_entry) {
            (Some(o), Some(t)) => {
                let ours_changed = o.digest != b.digest;
                let theirs_changed = t.digest != b.digest;
                match (ours_changed, theirs_changed) {
                    (false, false) => {}
                    (true, false) => {
                        if b.key.track {
                            report
                                .tracks_kept_from_ours
                                .push(part_display_name(&b.key, ours_meta.as_ref()));
                        }
                    }
                    (false, true) => {
                        let incoming_idx = incoming_entries.len();
                        incoming_entries.push(IncomingEntry {
                            theirs_part_idx: t.part_idx,
                            role: IncomingRole::ReplaceInPlace,
                        });
                        replaced_ours_parts.insert(o.part_idx, incoming_idx);
                        report
                            .tracks_taken_from_theirs
                            .push(part_display_name(&b.key, theirs_meta.as_ref()));
                    }
                    (true, true) => {
                        if o.digest == t.digest {
                            // Both branches made the exact same change.
                        } else {
                            let ckey = b.key.conflict_key();
                            match picks.get(&ckey).copied() {
                                Some(TrackPick::Ours) => {
                                    report
                                        .tracks_kept_from_ours
                                        .push(part_display_name(&b.key, ours_meta.as_ref()));
                                }
                                Some(TrackPick::Theirs) => {
                                    let incoming_idx = incoming_entries.len();
                                    incoming_entries.push(IncomingEntry {
                                        theirs_part_idx: t.part_idx,
                                        role: IncomingRole::ReplaceInPlace,
                                    });
                                    replaced_ours_parts.insert(o.part_idx, incoming_idx);
                                    report
                                        .tracks_taken_from_theirs
                                        .push(part_display_name(&b.key, theirs_meta.as_ref()));
                                }
                                None => {
                                    conflicts.push(build_conflict(
                                        &b.key,
                                        Some(b.masked_part),
                                        Some(o.masked_part),
                                        Some(t.masked_part),
                                        base_meta.as_ref(),
                                        ours_meta.as_ref(),
                                        theirs_meta.as_ref(),
                                        &ours_ctx,
                                        &theirs_ctx,
                                    ));
                                }
                            }
                        }
                    }
                }
            }
            (Some(o), None) => {
                let ours_changed = o.digest != b.digest;
                if !ours_changed {
                    removed_ours_part_indices.insert(o.part_idx);
                    report
                        .tracks_removed_from_theirs
                        .push(part_display_name(&b.key, base_meta.as_ref()));
                } else {
                    let ckey = b.key.conflict_key();
                    match picks.get(&ckey).copied() {
                        Some(TrackPick::Ours) => {
                            report
                                .tracks_kept_from_ours
                                .push(part_display_name(&b.key, ours_meta.as_ref()));
                        }
                        Some(TrackPick::Theirs) => {
                            removed_ours_part_indices.insert(o.part_idx);
                            report
                                .tracks_removed_from_theirs
                                .push(part_display_name(&b.key, base_meta.as_ref()));
                        }
                        None => {
                            conflicts.push(build_conflict(
                                &b.key,
                                Some(b.masked_part),
                                Some(o.masked_part),
                                None,
                                base_meta.as_ref(),
                                ours_meta.as_ref(),
                                theirs_meta.as_ref(),
                                &ours_ctx,
                                &theirs_ctx,
                            ));
                        }
                    }
                }
            }
            (None, Some(t)) => {
                let theirs_changed = t.digest != b.digest;
                if !theirs_changed {
                    kept_deleted_theirs_part_indices.insert(t.part_idx);
                } else {
                    let ckey = b.key.conflict_key();
                    match picks.get(&ckey).copied() {
                        Some(TrackPick::Ours) => {
                            kept_deleted_theirs_part_indices.insert(t.part_idx);
                            report
                                .tracks_kept_from_ours
                                .push(part_display_name(&b.key, base_meta.as_ref()));
                        }
                        Some(TrackPick::Theirs) => {
                            incoming_entries.push(IncomingEntry {
                                theirs_part_idx: t.part_idx,
                                role: IncomingRole::SpliceTrack,
                            });
                            report
                                .tracks_taken_from_theirs
                                .push(part_display_name(&b.key, theirs_meta.as_ref()));
                        }
                        None => {
                            conflicts.push(build_conflict(
                                &b.key,
                                Some(b.masked_part),
                                None,
                                Some(t.masked_part),
                                base_meta.as_ref(),
                                ours_meta.as_ref(),
                                theirs_meta.as_ref(),
                                &ours_ctx,
                                &theirs_ctx,
                            ));
                        }
                    }
                }
            }
            (None, None) => {}
        }
    }

    // 2. Parts added on `ours` (not in `base`).
    for o in &ours_indexed {
        if base_by_key.contains_key(&o.key) {
            continue;
        }
        if o.key.track {
            report
                .tracks_kept_from_ours
                .push(part_display_name(&o.key, ours_meta.as_ref()));
        }
    }

    // 3. Parts added on `theirs` (not in `base`).
    for t in &theirs_indexed {
        if base_by_key.contains_key(&t.key) {
            continue;
        }
        if t.key.track {
            if let Some(&oi) = ours_by_key.get(&t.key)
                && ours_indexed[oi].digest == t.digest
            {
                // Identical track added on both branches: keep `ours` verbatim without duplicating.
                continue;
            }
            incoming_entries.push(IncomingEntry {
                theirs_part_idx: t.part_idx,
                role: IncomingRole::SpliceTrack,
            });
            report
                .tracks_added_from_theirs
                .push(part_display_name(&t.key, theirs_meta.as_ref()));
        } else if let Some(&oi) = ours_by_key.get(&t.key) {
            let o = &ours_indexed[oi];
            if o.digest != t.digest {
                let ckey = t.key.conflict_key();
                match picks.get(&ckey).copied() {
                    Some(TrackPick::Ours) => {
                        report
                            .tracks_kept_from_ours
                            .push(part_display_name(&t.key, ours_meta.as_ref()));
                    }
                    Some(TrackPick::Theirs) => {
                        let incoming_idx = incoming_entries.len();
                        incoming_entries.push(IncomingEntry {
                            theirs_part_idx: t.part_idx,
                            role: IncomingRole::ReplaceInPlace,
                        });
                        replaced_ours_parts.insert(o.part_idx, incoming_idx);
                        report
                            .tracks_taken_from_theirs
                            .push(part_display_name(&t.key, theirs_meta.as_ref()));
                    }
                    None => {
                        conflicts.push(build_conflict(
                            &t.key,
                            None,
                            Some(o.masked_part),
                            Some(t.masked_part),
                            base_meta.as_ref(),
                            ours_meta.as_ref(),
                            theirs_meta.as_ref(),
                            &ours_ctx,
                            &theirs_ctx,
                        ));
                    }
                }
            }
        }
    }

    if !conflicts.is_empty() {
        report.conflicts = conflicts.clone();
        return Ok(MergeOutcome::Conflicts { conflicts, report });
    }

    // 4. Two-pass ID collision remapping over surviving `ours` + all incoming `theirs` parts.
    let surviving_ours_refs: Vec<&Part> = ours_tree
        .parts
        .iter()
        .enumerate()
        .filter(|(idx, _)| {
            !removed_ours_part_indices.contains(idx) && !replaced_ours_parts.contains_key(idx)
        })
        .map(|(_, p)| p)
        .collect();
    let surviving_ours_scan = scan_parts_ids(&surviving_ours_refs, false)?;

    let ours_all_refs: Vec<&Part> = ours_tree.parts.iter().collect();
    let theirs_all_refs: Vec<&Part> = theirs_tree.parts.iter().collect();
    let ours_full_scan = scan_parts_ids(&ours_all_refs, false)?;
    let theirs_full_scan = scan_parts_ids(&theirs_all_refs, false)?;

    let ours_header_next_pointee = scan_header_next_pointee_id(&ours_tree.parts)?;
    let theirs_header_next_pointee = scan_header_next_pointee_id(&theirs_tree.parts)?;

    let max_track_floor = ours_full_scan
        .max_track_id
        .max(theirs_full_scan.max_track_id);
    let next_pointee_floor = ours_header_next_pointee
        .unwrap_or(0)
        .max(theirs_header_next_pointee.unwrap_or(0))
        .max(ours_full_scan.max_pointee_id + 1)
        .max(theirs_full_scan.max_pointee_id + 1);

    let incoming_refs: Vec<&Part> = incoming_entries
        .iter()
        .map(|e| &theirs_tree.parts[e.theirs_part_idx])
        .collect();

    let plan = build_remap_plan(
        &surviving_ours_scan,
        max_track_floor,
        next_pointee_floor,
        &incoming_refs,
    )?;

    let mut rewritten_incoming: Vec<Option<Part>> = incoming_refs
        .iter()
        .enumerate()
        .map(|(idx, part)| rewrite_incoming_part(part, idx, &plan).map(Some))
        .collect::<Result<Vec<_>, _>>()?;

    // Track removed ReturnTrack ordinals on each side for SendsPre / TrackSendHolder parity.
    let removed_ours_return_indices: Vec<usize> = ours_tree
        .parts
        .iter()
        .enumerate()
        .filter(|(_, p)| p.kind == PartKind::Track && p.tag.as_deref() == Some("ReturnTrack"))
        .enumerate()
        .filter_map(|(ord, (part_idx, _))| {
            removed_ours_part_indices.contains(&part_idx).then_some(ord)
        })
        .collect();
    let removed_theirs_return_indices: Vec<usize> = theirs_tree
        .parts
        .iter()
        .enumerate()
        .filter(|(_, p)| p.kind == PartKind::Track && p.tag.as_deref() == Some("ReturnTrack"))
        .enumerate()
        .filter_map(|(ord, (part_idx, _))| {
            kept_deleted_theirs_part_indices
                .contains(&part_idx)
                .then_some(ord)
        })
        .collect();

    // 5. Assemble merged tree preserving `ours` verbatim for untouched parts and GroupTrack contiguity.
    let mut merged_parts: Vec<Part> =
        Vec::with_capacity(ours_tree.parts.len() + incoming_entries.len());
    let mut part_from_theirs: Vec<bool> =
        Vec::with_capacity(ours_tree.parts.len() + incoming_entries.len());
    let mut rehomed_tracks: Vec<Part> = Vec::new();

    for (idx, part) in ours_tree.parts.iter().enumerate() {
        if removed_ours_part_indices.contains(&idx) {
            continue;
        }
        if let Some(&incoming_idx) = replaced_ours_parts.get(&idx) {
            let new_part = rewritten_incoming[incoming_idx]
                .take()
                .expect("each incoming entry is consumed once");
            if part.kind == PartKind::Track {
                let old_gid = extract_track_group_id(part)?;
                let new_gid = extract_track_group_id(&new_part)?;
                if old_gid == new_gid && part.tag == new_part.tag {
                    merged_parts.push(new_part);
                    part_from_theirs.push(true);
                } else {
                    rehomed_tracks.push(new_part);
                }
            } else {
                merged_parts.push(new_part);
                part_from_theirs.push(true);
            }
        } else {
            merged_parts.push(part.clone());
            part_from_theirs.push(false);
        }
    }

    let mut spliced_regular: Vec<Part> = Vec::new();
    let mut spliced_returns: Vec<Part> = Vec::new();
    for (idx, entry) in incoming_entries.iter().enumerate() {
        if matches!(entry.role, IncomingRole::SpliceTrack)
            && let Some(part) = rewritten_incoming[idx].take()
        {
            if part.tag.as_deref() == Some("ReturnTrack") {
                spliced_returns.push(part);
            } else {
                spliced_regular.push(part);
            }
        }
    }
    for part in rehomed_tracks {
        if part.tag.as_deref() == Some("ReturnTrack") {
            spliced_returns.push(part);
        } else {
            spliced_regular.push(part);
        }
    }

    if !spliced_regular.is_empty() || !spliced_returns.is_empty() {
        let mut tracks_close_idx =
            ensure_tracks_close_gap(&mut merged_parts, &mut part_from_theirs)?;
        for part in spliced_regular {
            let insert_idx = if let Some(gid) = extract_track_group_id(&part)?
                && let Some(group_end) = find_group_end_insert_idx(&merged_parts, gid)?
            {
                group_end
            } else {
                first_return_or_tracks_close_idx(&merged_parts, tracks_close_idx)
            };
            merged_parts.insert(insert_idx, part);
            part_from_theirs.insert(insert_idx, true);
            if insert_idx <= tracks_close_idx {
                tracks_close_idx += 1;
            }
        }
        for part in spliced_returns {
            merged_parts.insert(tracks_close_idx, part);
            part_from_theirs.insert(tracks_close_idx, true);
            tracks_close_idx += 1;
        }
    }

    let mut merged_tree = Tree {
        parts: merged_parts,
    };

    // 6. Reconcile deleted groups/routing, SendsPre/TrackSendHolder parity, Scenes parity, and NextPointeeId.
    let mut next_pointee_id = plan.new_next_pointee_id;
    reconcile_deleted_groups_and_routing(&mut merged_tree)?;
    reconcile_sends_parity(
        &mut merged_tree,
        &mut next_pointee_id,
        &removed_ours_return_indices,
        &removed_theirs_return_indices,
        &part_from_theirs,
    )?;
    reconcile_scenes_parity(&mut merged_tree)?;
    if !incoming_entries.is_empty()
        || !removed_ours_return_indices.is_empty()
        || next_pointee_id > ours_header_next_pointee.unwrap_or(0)
    {
        update_next_pointee_id(&mut merged_tree, next_pointee_id)?;
    }

    // 7. Rejoin and validate every Ableton Live XML invariant before returning Clean.
    let document = join(&merged_tree);
    validate_merged_xml(&document)?;

    Ok(MergeOutcome::Clean { document, report })
}
