//! Two-pass ID scanner, collision remap planner, and surgical byte-span rewriter for Ableton Live XML.
//!
//! Global namespaces (`Track Id`, `PointeeId` across `Pointee`, `*AutomationTarget`,
//! `*ModulationTarget`, and `ControllerTargets.*`) are deduplicated across the entire merged set,
//! while container-local namespaces (`<Devices>`, `<ArrangerAutomation><Events>`, `<MidiClip>`
//! `NoteId`) are deduplicated strictly within their enclosing container so untouched XML stays
//! verbatim.

use std::collections::{BTreeMap, HashMap, HashSet};

use dit_core::{DawError, Leaf, LeafKind, Part, PartKind, Tree};

use super::xml::{
    BLOB_TAGS, ROUTING_PARENT_TAGS, ROUTING_TRACK_RE, ScanEvent, TRACK_TAGS, apply_edits,
    attr_span, is_pointee_def_tag, scan_xml_tags,
};

#[derive(Debug, Default)]
pub(crate) struct IdScan {
    pub(crate) track_ids: HashSet<i64>,
    pub(crate) max_track_id: i64,
    pub(crate) pointee_ids: HashSet<i64>,
    pub(crate) max_pointee_id: i64,
    pub(crate) next_pointee_id: Option<i64>,
}

/// Scans all `LeafKind::Text` leaves across `parts`, skipping `LeafKind::Blob` leaves while
/// keeping the XML tag stack balanced across every open/close tag.
///
/// When `standalone_parts` is `true`, each part is scanned as a standalone track/section root
/// (`stack` resets between parts); when `false`, `parts` form a document-order slice whose
/// balanced Track/Section parts may be omitted without affecting enclosing `<LiveSet><Tracks>`
/// depth.
pub(crate) fn scan_parts_ids(parts: &[&Part], standalone_parts: bool) -> Result<IdScan, DawError> {
    let mut scan = IdScan::default();
    let mut stack: Vec<String> = Vec::new();
    for part in parts {
        if standalone_parts {
            stack.clear();
        }
        for leaf in &part.leaves {
            if leaf.kind == LeafKind::Blob {
                continue;
            }
            scan_xml_tags(&leaf.bytes, |ev| {
                match ev {
                    ScanEvent::Open {
                        name,
                        attrs,
                        self_closing,
                        ..
                    } => {
                        let in_blob = stack.iter().any(|tag| BLOB_TAGS.contains(&tag.as_str()));
                        if !in_blob {
                            let parent = stack.last().map(String::as_str);
                            let grand_parent = stack
                                .len()
                                .checked_sub(2)
                                .and_then(|i| stack.get(i))
                                .map(String::as_str);

                            if name == "NextPointeeId"
                                && parent == Some("LiveSet")
                                && let Some(v) = attr_span(&attrs, "Value")
                                    .and_then(|a| a.value.parse::<i64>().ok())
                            {
                                scan.next_pointee_id = Some(v);
                            }

                            let is_track = if standalone_parts {
                                stack.is_empty() && TRACK_TAGS.contains(&name.as_str())
                            } else {
                                parent == Some("Tracks")
                                    && grand_parent == Some("LiveSet")
                                    && TRACK_TAGS.contains(&name.as_str())
                            };
                            if is_track
                                && let Some(id) = attr_span(&attrs, "Id")
                                    .and_then(|a| a.value.parse::<i64>().ok())
                            {
                                scan.track_ids.insert(id);
                                scan.max_track_id = scan.max_track_id.max(id);
                            }

                            if is_pointee_def_tag(&name)
                                && let Some(id) = attr_span(&attrs, "Id")
                                    .and_then(|a| a.value.parse::<i64>().ok())
                            {
                                scan.pointee_ids.insert(id);
                                scan.max_pointee_id = scan.max_pointee_id.max(id);
                            }
                        }

                        if !self_closing {
                            stack.push(name);
                        }
                    }
                    ScanEvent::Close { .. } => {
                        stack.pop();
                    }
                }
                Ok(())
            })?;
        }
    }
    Ok(scan)
}

/// Reads `<LiveSet><NextPointeeId Value="..." />` from a split tree's Gap parts without scanning
/// track bodies.
pub(crate) fn scan_header_next_pointee_id(parts: &[Part]) -> Result<Option<i64>, DawError> {
    let mut stack: Vec<String> = Vec::new();
    let mut found = None;
    for part in parts {
        if part.kind != PartKind::Gap {
            continue;
        }
        for leaf in &part.leaves {
            if leaf.kind != LeafKind::Text {
                continue;
            }
            scan_xml_tags(&leaf.bytes, |ev| {
                match ev {
                    ScanEvent::Open {
                        name,
                        attrs,
                        self_closing,
                        ..
                    } => {
                        if name == "NextPointeeId"
                            && stack.last().map(String::as_str) == Some("LiveSet")
                            && let Some(v) =
                                attr_span(&attrs, "Value").and_then(|a| a.value.parse::<i64>().ok())
                        {
                            found = Some(v);
                        }
                        if !self_closing {
                            stack.push(name);
                        }
                    }
                    ScanEvent::Close { .. } => {
                        stack.pop();
                    }
                }
                Ok(())
            })?;
            if found.is_some() {
                return Ok(found);
            }
        }
    }
    Ok(found)
}

/// Extracts a Track part's direct-child `<TrackGroupId Value="..." />` (`Some(gid)` for
/// `gid >= 0`, `None` for `-1` or absent).
pub(crate) fn extract_track_group_id(part: &Part) -> Result<Option<i64>, DawError> {
    let mut stack: Vec<String> = Vec::new();
    let mut found = None;
    for leaf in &part.leaves {
        if leaf.kind == LeafKind::Blob {
            continue;
        }
        scan_xml_tags(&leaf.bytes, |ev| {
            match ev {
                ScanEvent::Open {
                    name,
                    attrs,
                    self_closing,
                    ..
                } => {
                    let in_blob = stack.iter().any(|tag| BLOB_TAGS.contains(&tag.as_str()));
                    if !in_blob
                        && stack.len() == 1
                        && name == "TrackGroupId"
                        && let Some(gid) =
                            attr_span(&attrs, "Value").and_then(|a| a.value.parse::<i64>().ok())
                        && gid >= 0
                    {
                        found = Some(gid);
                    }
                    if !self_closing {
                        stack.push(name);
                    }
                }
                ScanEvent::Close { .. } => {
                    stack.pop();
                }
            }
            Ok(())
        })?;
        if found.is_some() {
            return Ok(found);
        }
    }
    Ok(found)
}

#[derive(Debug, Default, Clone)]
pub(crate) struct ClipNotePlan {
    pub(crate) note_id_map: HashMap<i64, i64>,
    pub(crate) next_note_id: i64,
}

pub(crate) struct RemapPlan {
    pub(crate) track_id_map: BTreeMap<i64, i64>,
    pub(crate) pointee_id_map: BTreeMap<i64, i64>,
    /// Per-incoming-part device ID remap (container-local per `<Devices>`, occurrence order).
    pub(crate) device_id_maps: Vec<Vec<Option<i64>>>,
    /// Per-incoming-part arrangement clip ID remap (container-local per `<Events>`, occurrence order).
    pub(crate) arr_clip_id_maps: Vec<Vec<Option<i64>>>,
    /// Per-incoming-part, per-`MidiClip` note ID remap (container-local per `<MidiClip>`) and next ID.
    pub(crate) clip_note_plans: Vec<Vec<ClipNotePlan>>,
    pub(crate) new_next_pointee_id: i64,
}

/// Pass 1: builds complete remap tables across all incoming `theirs` parts (added tracks, taken
/// tracks, restored tracks, and taken sections) BEFORE rewriting any XML so forward references
/// (`<AutomationEnvelopes>` before `<DeviceChain>`, cross-track routing, and `<TrackGroupId>`)
/// resolve cleanly in Pass 2.
pub(crate) fn build_remap_plan(
    surviving_ours_scan: &IdScan,
    max_track_floor: i64,
    next_pointee_floor: i64,
    incoming_parts: &[&Part],
) -> Result<RemapPlan, DawError> {
    let mut next_track_id = max_track_floor + 1;
    let mut next_pointee_id = next_pointee_floor;

    let mut occupied_tracks = surviving_ours_scan.track_ids.clone();
    let mut occupied_pointees = surviving_ours_scan.pointee_ids.clone();

    let mut track_id_map = BTreeMap::new();
    let mut pointee_id_map = BTreeMap::new();
    let mut device_id_maps = Vec::with_capacity(incoming_parts.len());
    let mut arr_clip_id_maps = Vec::with_capacity(incoming_parts.len());
    let mut clip_note_plans = Vec::with_capacity(incoming_parts.len());

    for part in incoming_parts {
        let mut track_devices = Vec::new();
        let mut track_clips = Vec::new();
        let mut track_note_plans: Vec<ClipNotePlan> = Vec::new();

        let mut device_scopes: Vec<(HashSet<i64>, i64)> = Vec::new();
        let mut arr_clip_scope: Option<(HashSet<i64>, i64)> = None;
        let mut active_clip_idx: Option<usize> = None;
        let mut active_clip_notes: HashSet<i64> = HashSet::new();
        let mut active_clip_max_note: i64 = 0;

        let mut stack: Vec<String> = Vec::new();
        for leaf in &part.leaves {
            if leaf.kind == LeafKind::Blob {
                continue;
            }
            scan_xml_tags(&leaf.bytes, |ev| {
                match ev {
                    ScanEvent::Open {
                        name,
                        attrs,
                        self_closing,
                        ..
                    } => {
                        let in_blob = stack.iter().any(|tag| BLOB_TAGS.contains(&tag.as_str()));
                        if !in_blob {
                            let parent = stack.last().map(String::as_str);
                            let grand_parent = stack
                                .len()
                                .checked_sub(2)
                                .and_then(|i| stack.get(i))
                                .map(String::as_str);

                            if stack.is_empty()
                                && TRACK_TAGS.contains(&name.as_str())
                                && let Some(old_id) = attr_span(&attrs, "Id")
                                    .and_then(|a| a.value.parse::<i64>().ok())
                            {
                                if occupied_tracks.contains(&old_id) {
                                    let new_id = next_track_id;
                                    next_track_id += 1;
                                    occupied_tracks.insert(new_id);
                                    track_id_map.insert(old_id, new_id);
                                } else {
                                    occupied_tracks.insert(old_id);
                                }
                            }

                            if is_pointee_def_tag(&name)
                                && let Some(old_id) = attr_span(&attrs, "Id")
                                    .and_then(|a| a.value.parse::<i64>().ok())
                            {
                                if occupied_pointees.contains(&old_id) {
                                    let new_id = next_pointee_id;
                                    next_pointee_id += 1;
                                    occupied_pointees.insert(new_id);
                                    pointee_id_map.insert(old_id, new_id);
                                } else {
                                    occupied_pointees.insert(old_id);
                                    next_pointee_id = next_pointee_id.max(old_id + 1);
                                }
                            }

                            if name == "Devices" && !self_closing {
                                device_scopes.push((HashSet::new(), 0));
                            } else if parent == Some("Devices")
                                && let Some((seen, max_id)) = device_scopes.last_mut()
                                && let Some(old_id) = attr_span(&attrs, "Id")
                                    .and_then(|a| a.value.parse::<i64>().ok())
                            {
                                if seen.contains(&old_id) {
                                    let new_id = (*max_id + 1).max(old_id + 1);
                                    *max_id = new_id;
                                    seen.insert(new_id);
                                    track_devices.push(Some(new_id));
                                } else {
                                    *max_id = (*max_id).max(old_id);
                                    seen.insert(old_id);
                                    track_devices.push(None);
                                }
                            }

                            if name == "Events"
                                && parent == Some("ArrangerAutomation")
                                && !self_closing
                            {
                                arr_clip_scope = Some((HashSet::new(), 0));
                            } else if matches!(name.as_str(), "MidiClip" | "AudioClip")
                                && parent == Some("Events")
                                && grand_parent == Some("ArrangerAutomation")
                                && let Some((seen, max_id)) = arr_clip_scope.as_mut()
                                && let Some(old_id) = attr_span(&attrs, "Id")
                                    .and_then(|a| a.value.parse::<i64>().ok())
                            {
                                if seen.contains(&old_id) {
                                    let new_id = (*max_id + 1).max(old_id + 1);
                                    *max_id = new_id;
                                    seen.insert(new_id);
                                    track_clips.push(Some(new_id));
                                } else {
                                    *max_id = (*max_id).max(old_id);
                                    seen.insert(old_id);
                                    track_clips.push(None);
                                }
                            }

                            if name == "MidiClip" && !self_closing {
                                track_note_plans.push(ClipNotePlan::default());
                                active_clip_idx = Some(track_note_plans.len() - 1);
                                active_clip_notes.clear();
                                active_clip_max_note = 0;
                            }

                            if name == "MidiNoteEvent"
                                && let Some(clip_idx) = active_clip_idx
                                && let Some(old_note) = attr_span(&attrs, "NoteId")
                                    .and_then(|a| a.value.parse::<i64>().ok())
                            {
                                let assigned = if active_clip_notes.contains(&old_note) {
                                    let new_note = (active_clip_max_note + 1).max(old_note + 1);
                                    active_clip_notes.insert(new_note);
                                    track_note_plans[clip_idx]
                                        .note_id_map
                                        .insert(old_note, new_note);
                                    new_note
                                } else {
                                    active_clip_notes.insert(old_note);
                                    old_note
                                };
                                active_clip_max_note = active_clip_max_note.max(assigned);
                            }
                        }

                        if !self_closing {
                            stack.push(name);
                        }
                    }
                    ScanEvent::Close { name, .. } => {
                        let in_blob = stack
                            .iter()
                            .take(stack.len().saturating_sub(1))
                            .any(|tag| BLOB_TAGS.contains(&tag.as_str()));
                        stack.pop();
                        if !in_blob {
                            if name == "Devices" {
                                device_scopes.pop();
                            }
                            if name == "Events"
                                && stack.last().map(String::as_str) == Some("ArrangerAutomation")
                            {
                                arr_clip_scope = None;
                            }
                            if name == "MidiClip"
                                && let Some(clip_idx) = active_clip_idx.take()
                            {
                                track_note_plans[clip_idx].next_note_id = active_clip_max_note + 1;
                            }
                        }
                    }
                }
                Ok(())
            })?;
        }

        device_id_maps.push(track_devices);
        arr_clip_id_maps.push(track_clips);
        clip_note_plans.push(track_note_plans);
    }

    Ok(RemapPlan {
        track_id_map,
        pointee_id_map,
        device_id_maps,
        arr_clip_id_maps,
        clip_note_plans,
        new_next_pointee_id: next_pointee_id,
    })
}

/// Pass 2: rewrites one incoming `theirs` part's `Text` leaves according to `plan`, preserving
/// every `LeafKind::Blob` leaf byte-for-byte verbatim.
pub(crate) fn rewrite_incoming_part(
    part: &Part,
    part_idx: usize,
    plan: &RemapPlan,
) -> Result<Part, DawError> {
    let mut new_part_id = part.id.clone();
    let mut new_leaves = Vec::with_capacity(part.leaves.len());

    let mut stack: Vec<String> = Vec::new();
    let mut device_cursor = 0usize;
    let mut arr_clip_cursor = 0usize;
    let mut midi_clip_cursor = 0usize;
    let mut active_midi_clip: Option<usize> = None;

    for leaf in &part.leaves {
        if leaf.kind == LeafKind::Blob {
            new_leaves.push(leaf.clone());
            continue;
        }

        let mut edits: Vec<(usize, usize, String)> = Vec::new();
        scan_xml_tags(&leaf.bytes, |ev| {
            match ev {
                ScanEvent::Open {
                    name,
                    attrs,
                    self_closing,
                    ..
                } => {
                    let in_blob = stack.iter().any(|tag| BLOB_TAGS.contains(&tag.as_str()));
                    if !in_blob {
                        let parent = stack.last().map(String::as_str);
                        let grand_parent = stack
                            .len()
                            .checked_sub(2)
                            .and_then(|i| stack.get(i))
                            .map(String::as_str);

                        // 1. Track root Id
                        if stack.is_empty()
                            && TRACK_TAGS.contains(&name.as_str())
                            && let Some(span) = attr_span(&attrs, "Id")
                            && let Ok(old_id) = span.value.parse::<i64>()
                            && let Some(&new_id) = plan.track_id_map.get(&old_id)
                        {
                            let rep = new_id.to_string();
                            new_part_id = Some(rep.clone());
                            edits.push((span.val_start, span.val_end, rep));
                        }

                        // 2. Direct-child TrackGroupId
                        if stack.len() == 1
                            && name == "TrackGroupId"
                            && let Some(span) = attr_span(&attrs, "Value")
                            && let Ok(old_group) = span.value.parse::<i64>()
                            && old_group >= 0
                            && let Some(&new_group) = plan.track_id_map.get(&old_group)
                        {
                            edits.push((span.val_start, span.val_end, new_group.to_string()));
                        }

                        // 3. Cross-track audio/MIDI routing (track I/O and device <SideChain><RoutedInput><Routable>)
                        if name == "Target"
                            && parent.is_some_and(|p| ROUTING_PARENT_TAGS.contains(&p))
                            && let Some(span) = attr_span(&attrs, "Value")
                            && let Some(caps) = ROUTING_TRACK_RE.captures(&span.value)
                        {
                            let prefix = &caps[1];
                            let old_tid: i64 = caps[2].parse().unwrap_or(-1);
                            let suffix = &caps[3];
                            if let Some(&new_tid) = plan.track_id_map.get(&old_tid) {
                                let new_target = format!("{prefix}/Track.{new_tid}{suffix}");
                                edits.push((span.val_start, span.val_end, new_target));
                            }
                        }

                        // 4. Pointee definitions (Pointee, *AutomationTarget, *ModulationTarget, ControllerTargets.*)
                        if is_pointee_def_tag(&name)
                            && let Some(span) = attr_span(&attrs, "Id")
                            && let Ok(old_id) = span.value.parse::<i64>()
                            && let Some(&new_id) = plan.pointee_id_map.get(&old_id)
                        {
                            edits.push((span.val_start, span.val_end, new_id.to_string()));
                        }

                        // 5. Pointee references (EnvelopeTarget/PointeeId, MacroMapping/PointeeId, TargetId)
                        if matches!(name.as_str(), "PointeeId" | "TargetId")
                            && let Some(span) = attr_span(&attrs, "Value")
                            && let Ok(old_id) = span.value.parse::<i64>()
                            && old_id > 0
                            && let Some(&new_id) = plan.pointee_id_map.get(&old_id)
                        {
                            edits.push((span.val_start, span.val_end, new_id.to_string()));
                        }

                        // 6. Device IDs under <Devices> (only rewritten on intra-container collision)
                        if parent == Some("Devices")
                            && let Some(span) = attr_span(&attrs, "Id")
                            && span.value.parse::<i64>().is_ok()
                        {
                            if let Some(Some(new_dev_id)) = plan
                                .device_id_maps
                                .get(part_idx)
                                .and_then(|v| v.get(device_cursor))
                            {
                                edits.push((span.val_start, span.val_end, new_dev_id.to_string()));
                            }
                            device_cursor += 1;
                        }

                        // 7. Arrangement clip IDs under <ArrangerAutomation><Events>
                        if matches!(name.as_str(), "MidiClip" | "AudioClip")
                            && parent == Some("Events")
                            && grand_parent == Some("ArrangerAutomation")
                            && let Some(span) = attr_span(&attrs, "Id")
                            && span.value.parse::<i64>().is_ok()
                        {
                            if let Some(Some(new_clip_id)) = plan
                                .arr_clip_id_maps
                                .get(part_idx)
                                .and_then(|v| v.get(arr_clip_cursor))
                            {
                                edits.push((span.val_start, span.val_end, new_clip_id.to_string()));
                            }
                            arr_clip_cursor += 1;
                        }

                        // 8. MIDI clip NoteId & NoteIdGenerator/NextId
                        if name == "MidiClip" && !self_closing {
                            active_midi_clip = Some(midi_clip_cursor);
                            midi_clip_cursor += 1;
                        }

                        if matches!(name.as_str(), "MidiNoteEvent" | "PerNoteEventList")
                            && let Some(clip_idx) = active_midi_clip
                            && let Some(span) = attr_span(&attrs, "NoteId")
                            && let Ok(old_note) = span.value.parse::<i64>()
                            && let Some(&new_note) = plan
                                .clip_note_plans
                                .get(part_idx)
                                .and_then(|v| v.get(clip_idx))
                                .and_then(|cp| cp.note_id_map.get(&old_note))
                        {
                            edits.push((span.val_start, span.val_end, new_note.to_string()));
                        }

                        if name == "NextId"
                            && parent == Some("NoteIdGenerator")
                            && let Some(clip_idx) = active_midi_clip
                            && let Some(span) = attr_span(&attrs, "Value")
                            && let Some(cp) = plan
                                .clip_note_plans
                                .get(part_idx)
                                .and_then(|v| v.get(clip_idx))
                        {
                            let old_next = span.value.parse::<i64>().unwrap_or(1);
                            let target_next = old_next.max(cp.next_note_id);
                            if target_next != old_next {
                                edits.push((span.val_start, span.val_end, target_next.to_string()));
                            }
                        }
                    }

                    if !self_closing {
                        stack.push(name);
                    }
                }
                ScanEvent::Close { name, .. } => {
                    let in_blob = stack
                        .iter()
                        .take(stack.len().saturating_sub(1))
                        .any(|tag| BLOB_TAGS.contains(&tag.as_str()));
                    if !in_blob && name == "MidiClip" {
                        active_midi_clip = None;
                    }
                    stack.pop();
                }
            }
            Ok(())
        })?;

        let updated = apply_edits(&leaf.bytes, &mut edits)?;
        new_leaves.push(Leaf {
            kind: LeafKind::Text,
            tag: leaf.tag.clone(),
            bytes: updated,
        });
    }

    Ok(Part {
        kind: part.kind,
        tag: part.tag.clone(),
        id: new_part_id,
        leaves: new_leaves,
    })
}

/// Updates `<LiveSet><NextPointeeId Value="..." />` in the header Gap part of `tree` when present
/// and different from `new_value`.
pub(crate) fn update_next_pointee_id(tree: &mut Tree, new_value: i64) -> Result<(), DawError> {
    let mut stack: Vec<String> = Vec::new();
    for part in &mut tree.parts {
        if part.kind != PartKind::Gap {
            continue;
        }
        for leaf in &mut part.leaves {
            if leaf.kind != LeafKind::Text {
                continue;
            }
            let mut edits = Vec::new();
            let mut found = false;
            scan_xml_tags(&leaf.bytes, |ev| {
                match ev {
                    ScanEvent::Open {
                        name,
                        attrs,
                        self_closing,
                        ..
                    } => {
                        if name == "NextPointeeId"
                            && stack.last().map(String::as_str) == Some("LiveSet")
                            && let Some(span) = attr_span(&attrs, "Value")
                        {
                            found = true;
                            let cur = span.value.parse::<i64>().unwrap_or(0);
                            if cur != new_value {
                                edits.push((span.val_start, span.val_end, new_value.to_string()));
                            }
                        }
                        if !self_closing {
                            stack.push(name);
                        }
                    }
                    ScanEvent::Close { .. } => {
                        stack.pop();
                    }
                }
                Ok(())
            })?;
            if found {
                if !edits.is_empty() {
                    leaf.bytes = apply_edits(&leaf.bytes, &mut edits)?;
                }
                return Ok(());
            }
        }
    }
    Ok(())
}
