//! Post-splice structural parity reconciliation for merged Ableton Live XML:
//! - Orphaned `<TrackGroupId>` and dangling cross-track routing refs after track/group deletion
//! - `<ReturnTrack>` <-> `<SendsPre><SendPreBool>` <-> `<TrackSendHolder>` parity
//! - `<Scenes>` <-> `<ClipSlotList><ClipSlot>` / `<Slots><GroupTrackSlot>` parity
//!
//! Every reconciler is a strict no-op (zero byte edits) on tracks that already satisfy parity,
//! preserving untouched `ours` tracks and all `LeafKind::Blob` leaves byte-for-byte verbatim.

use std::collections::HashSet;
use std::fmt::Write as _;

use dit_core::{DawError, LeafKind, Part, PartKind, Tree};

use super::xml::{
    BLOB_TAGS, ROUTING_PARENT_TAGS, ROUTING_TRACK_RE, ScanEvent, apply_edits, attr_span,
    is_pointee_def_tag, scan_xml_tags,
};

/// Reconciles any surviving track that references a deleted `GroupTrack` via `<TrackGroupId>` or
/// a deleted track via cross-track audio/MIDI routing. Leaves already-valid tracks completely
/// untouched.
pub(crate) fn reconcile_deleted_groups_and_routing(tree: &mut Tree) -> Result<(), DawError> {
    let mut track_ids: HashSet<i64> = HashSet::new();
    let mut group_ids: HashSet<i64> = HashSet::new();
    for part in &tree.parts {
        if part.kind == PartKind::Track
            && let Some(id) = part.id.as_deref().and_then(|s| s.parse::<i64>().ok())
        {
            track_ids.insert(id);
            if part.tag.as_deref() == Some("GroupTrack") {
                group_ids.insert(id);
            }
        }
    }

    for part in &mut tree.parts {
        if part.kind != PartKind::Track {
            continue;
        }
        let own_id = part.id.as_deref().and_then(|s| s.parse::<i64>().ok());
        let mut orphaned_group = false;
        let mut stack: Vec<String> = Vec::new();

        for leaf in &mut part.leaves {
            if leaf.kind == LeafKind::Blob {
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

                            if stack.len() == 1
                                && name == "TrackGroupId"
                                && let Some(span) = attr_span(&attrs, "Value")
                                && let Ok(gid) = span.value.parse::<i64>()
                                && gid >= 0
                                && !group_ids.contains(&gid)
                            {
                                orphaned_group = true;
                                edits.push((span.val_start, span.val_end, "-1".to_owned()));
                            }

                            if orphaned_group
                                && name == "Target"
                                && parent == Some("AudioOutputRouting")
                                && let Some(span) = attr_span(&attrs, "Value")
                                && span.value == "AudioOut/GroupTrack"
                            {
                                edits.push((
                                    span.val_start,
                                    span.val_end,
                                    "AudioOut/Master".to_owned(),
                                ));
                            }

                            if name == "Target"
                                && parent.is_some_and(|p| ROUTING_PARENT_TAGS.contains(&p))
                                && let Some(span) = attr_span(&attrs, "Value")
                                && let Some(caps) = ROUTING_TRACK_RE.captures(&span.value)
                                && let Ok(target_tid) = caps[2].parse::<i64>()
                                && (!track_ids.contains(&target_tid) || Some(target_tid) == own_id)
                            {
                                let fallback = match &caps[1] {
                                    "AudioOut" => "AudioOut/Master",
                                    "AudioIn" => "AudioIn/None",
                                    "MidiOut" => "MidiOut/None",
                                    "MidiIn" => "MidiIn/None",
                                    _ => "AudioIn/None",
                                };
                                edits.push((span.val_start, span.val_end, fallback.to_owned()));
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
            if !edits.is_empty() {
                leaf.bytes = apply_edits(&leaf.bytes, &mut edits)?;
            }
        }
    }

    Ok(())
}

/// Ensures `<LiveSet><SendsPre>` and every non-Return track's `<DeviceChain><Mixer><Sends>`
/// `<TrackSendHolder>` list match the merged tree's `ReturnTrack` count.
///
/// Tracks whose send count already matches (with no removed returns from their side) are left
/// untouched byte-for-byte.
pub(crate) fn reconcile_sends_parity(
    tree: &mut Tree,
    next_pointee_id: &mut i64,
    removed_ours_return_indices: &[usize],
    removed_theirs_return_indices: &[usize],
    part_from_theirs: &[bool],
) -> Result<(), DawError> {
    let target_returns = tree
        .parts
        .iter()
        .filter(|p| p.kind == PartKind::Track && p.tag.as_deref() == Some("ReturnTrack"))
        .count();

    reconcile_sends_pre(tree, target_returns, removed_ours_return_indices)?;

    for (idx, part) in tree.parts.iter_mut().enumerate() {
        if part.kind != PartKind::Track {
            continue;
        }
        if !matches!(
            part.tag.as_deref(),
            Some("AudioTrack" | "MidiTrack" | "GroupTrack")
        ) {
            continue;
        }
        let from_theirs = part_from_theirs.get(idx).copied().unwrap_or(false);
        let removed_indices = if from_theirs {
            removed_theirs_return_indices
        } else {
            removed_ours_return_indices
        };
        reconcile_track_sends(part, target_returns, removed_indices, next_pointee_id)?;
    }

    Ok(())
}

fn reconcile_sends_pre(
    tree: &mut Tree,
    target_returns: usize,
    removed_ours_return_indices: &[usize],
) -> Result<(), DawError> {
    let mut stack: Vec<String> = Vec::new();
    for part in &mut tree.parts {
        if part.kind != PartKind::Gap {
            continue;
        }
        for leaf in &mut part.leaves {
            if leaf.kind != LeafKind::Text {
                continue;
            }
            let mut sends_pre_span: Option<(usize, usize, bool)> = None;
            let mut bool_values: Vec<String> = Vec::new();
            let mut in_sends_pre = false;

            scan_xml_tags(&leaf.bytes, |ev| {
                match ev {
                    ScanEvent::Open {
                        name,
                        attrs,
                        self_closing,
                        start,
                        end,
                    } => {
                        if name == "SendsPre" && stack.last().map(String::as_str) == Some("LiveSet")
                        {
                            sends_pre_span = Some((start, end, self_closing));
                            if !self_closing {
                                in_sends_pre = true;
                            }
                        } else if in_sends_pre && name == "SendPreBool" {
                            let val = attr_span(&attrs, "Value")
                                .map_or_else(|| "false".to_owned(), |a| a.value.clone());
                            bool_values.push(val);
                        }
                        if !self_closing {
                            stack.push(name);
                        }
                    }
                    ScanEvent::Close { name, end, .. } => {
                        stack.pop();
                        if in_sends_pre && name == "SendsPre" {
                            if let Some((open_start, _, _)) = sends_pre_span {
                                sends_pre_span = Some((open_start, end, false));
                            }
                            in_sends_pre = false;
                        }
                    }
                }
                Ok(())
            })?;

            if let Some((span_start, span_end, _)) = sends_pre_span {
                if removed_ours_return_indices.is_empty() && bool_values.len() == target_returns {
                    return Ok(());
                }
                let removed: HashSet<usize> = removed_ours_return_indices.iter().copied().collect();
                let mut next_vals: Vec<String> = bool_values
                    .into_iter()
                    .enumerate()
                    .filter_map(|(i, v)| (!removed.contains(&i)).then_some(v))
                    .collect();
                next_vals.truncate(target_returns);
                while next_vals.len() < target_returns {
                    next_vals.push("false".to_owned());
                }
                let replacement = if next_vals.is_empty() {
                    "<SendsPre />".to_owned()
                } else {
                    let mut buf = String::from("<SendsPre>\n");
                    for (i, val) in next_vals.iter().enumerate() {
                        let _ = writeln!(buf, "\t\t\t<SendPreBool Id=\"{i}\" Value=\"{val}\" />");
                    }
                    buf.push_str("\t\t</SendsPre>");
                    buf
                };
                let mut edits = vec![(span_start, span_end, replacement)];
                leaf.bytes = apply_edits(&leaf.bytes, &mut edits)?;
                return Ok(());
            }
        }
    }
    Ok(())
}

fn render_track_send_holder(id: usize, auto_id: i64, mod_id: i64) -> String {
    format!(
        concat!(
            "\t\t\t\t\t\t<TrackSendHolder Id=\"{id}\">\n",
            "\t\t\t\t\t\t\t<Send>\n",
            "\t\t\t\t\t\t\t\t<LomId Value=\"0\" />\n",
            "\t\t\t\t\t\t\t\t<Manual Value=\"0.0003162277571\" />\n",
            "\t\t\t\t\t\t\t\t<MidiControllerRange>\n",
            "\t\t\t\t\t\t\t\t\t<Min Value=\"0.0003162277571\" />\n",
            "\t\t\t\t\t\t\t\t\t<Max Value=\"1\" />\n",
            "\t\t\t\t\t\t\t\t</MidiControllerRange>\n",
            "\t\t\t\t\t\t\t\t<AutomationTarget Id=\"{auto_id}\">\n",
            "\t\t\t\t\t\t\t\t\t<LockEnvelope Value=\"0\" />\n",
            "\t\t\t\t\t\t\t\t</AutomationTarget>\n",
            "\t\t\t\t\t\t\t\t<ModulationTarget Id=\"{mod_id}\">\n",
            "\t\t\t\t\t\t\t\t\t<LockEnvelope Value=\"0\" />\n",
            "\t\t\t\t\t\t\t\t</ModulationTarget>\n",
            "\t\t\t\t\t\t\t</Send>\n",
            "\t\t\t\t\t\t\t<ActiveByUser Value=\"true\" />\n",
            "\t\t\t\t\t\t</TrackSendHolder>\n",
        ),
        id = id,
        auto_id = auto_id,
        mod_id = mod_id,
    )
}

struct SendHolderSpan {
    start: usize,
    end: usize,
    id_val_start: Option<usize>,
    id_val_end: Option<usize>,
    pointees: Vec<i64>,
}

fn reconcile_track_sends(
    part: &mut Part,
    target_returns: usize,
    removed_indices: &[usize],
    next_pointee_id: &mut i64,
) -> Result<(), DawError> {
    let mut removed_pointees: HashSet<i64> = HashSet::new();
    let mut stack: Vec<String> = Vec::new();
    let mut modified_leaf = false;

    for leaf in &mut part.leaves {
        if leaf.kind == LeafKind::Blob {
            continue;
        }
        let mut sends_open: Option<(usize, usize, bool)> = None;
        let mut sends_close_start: Option<usize> = None;
        let mut holders: Vec<SendHolderSpan> = Vec::new();
        let mut active_holder: Option<SendHolderSpan> = None;

        scan_xml_tags(&leaf.bytes, |ev| {
            match ev {
                ScanEvent::Open {
                    name,
                    attrs,
                    self_closing,
                    start,
                    end,
                } => {
                    let in_blob = stack.iter().any(|tag| BLOB_TAGS.contains(&tag.as_str()));
                    if !in_blob {
                        let parent = stack.last().map(String::as_str);
                        let grand_parent = stack
                            .len()
                            .checked_sub(2)
                            .and_then(|i| stack.get(i))
                            .map(String::as_str);

                        if name == "Sends"
                            && parent == Some("Mixer")
                            && grand_parent == Some("DeviceChain")
                            && sends_open.is_none()
                        {
                            sends_open = Some((start, end, self_closing));
                        } else if name == "TrackSendHolder"
                            && parent == Some("Sends")
                            && grand_parent == Some("Mixer")
                        {
                            let id_span = attr_span(&attrs, "Id");
                            let holder = SendHolderSpan {
                                start,
                                end,
                                id_val_start: id_span.map(|a| a.val_start),
                                id_val_end: id_span.map(|a| a.val_end),
                                pointees: Vec::new(),
                            };
                            if self_closing {
                                holders.push(holder);
                            } else {
                                active_holder = Some(holder);
                            }
                        } else if let Some(holder) = active_holder.as_mut()
                            && is_pointee_def_tag(&name)
                            && let Some(pid) =
                                attr_span(&attrs, "Id").and_then(|a| a.value.parse::<i64>().ok())
                        {
                            holder.pointees.push(pid);
                        }
                    }
                    if !self_closing {
                        stack.push(name);
                    }
                }
                ScanEvent::Close { name, start, end } => {
                    let in_blob = stack
                        .iter()
                        .take(stack.len().saturating_sub(1))
                        .any(|tag| BLOB_TAGS.contains(&tag.as_str()));
                    stack.pop();
                    if !in_blob {
                        if name == "TrackSendHolder"
                            && let Some(mut holder) = active_holder.take()
                        {
                            holder.end = end;
                            holders.push(holder);
                        } else if name == "Sends"
                            && stack.last().map(String::as_str) == Some("Mixer")
                            && sends_open.is_some()
                            && sends_close_start.is_none()
                        {
                            sends_close_start = Some(start);
                        }
                    }
                }
            }
            Ok(())
        })?;

        let Some((open_start, open_end, is_self_closing)) = sends_open else {
            continue;
        };
        if removed_indices.is_empty() && holders.len() == target_returns {
            return Ok(());
        }

        let removed_set: HashSet<usize> = removed_indices.iter().copied().collect();
        let mut edits: Vec<(usize, usize, String)> = Vec::new();

        if is_self_closing {
            if target_returns > 0 {
                let mut block = String::from("<Sends>\n");
                for i in 0..target_returns {
                    let auto_id = *next_pointee_id;
                    *next_pointee_id += 1;
                    let mod_id = *next_pointee_id;
                    *next_pointee_id += 1;
                    block.push_str(&render_track_send_holder(i, auto_id, mod_id));
                }
                block.push_str("\t\t\t\t\t</Sends>");
                edits.push((open_start, open_end, block));
            }
        } else if let Some(close_start) = sends_close_start {
            let mut surviving = 0usize;
            for (i, holder) in holders.iter().enumerate() {
                if removed_set.contains(&i) || surviving >= target_returns {
                    removed_pointees.extend(holder.pointees.iter().copied());
                    edits.push((holder.start, holder.end, String::new()));
                } else {
                    if let (Some(vs), Some(ve)) = (holder.id_val_start, holder.id_val_end)
                        && surviving != i
                    {
                        edits.push((vs, ve, surviving.to_string()));
                    }
                    surviving += 1;
                }
            }
            if surviving < target_returns {
                let mut added = String::new();
                for i in surviving..target_returns {
                    let auto_id = *next_pointee_id;
                    *next_pointee_id += 1;
                    let mod_id = *next_pointee_id;
                    *next_pointee_id += 1;
                    added.push_str(&render_track_send_holder(i, auto_id, mod_id));
                }
                edits.push((close_start, close_start, added));
            }
        }

        if !edits.is_empty() {
            leaf.bytes = apply_edits(&leaf.bytes, &mut edits)?;
            modified_leaf = true;
        }
        break;
    }

    if modified_leaf && !removed_pointees.is_empty() {
        strip_dangling_envelopes(part, &removed_pointees)?;
    }

    Ok(())
}

/// Removes any `<AutomationEnvelope>` inside `part` whose `<EnvelopeTarget><PointeeId>` targets a
/// PointeeId belonging to a removed `TrackSendHolder`.
fn strip_dangling_envelopes(
    part: &mut Part,
    removed_pointees: &HashSet<i64>,
) -> Result<(), DawError> {
    let mut stack: Vec<String> = Vec::new();
    for leaf in &mut part.leaves {
        if leaf.kind == LeafKind::Blob {
            continue;
        }
        let mut edits: Vec<(usize, usize, String)> = Vec::new();
        let mut env_start: Option<usize> = None;
        let mut env_dangling = false;

        scan_xml_tags(&leaf.bytes, |ev| {
            match ev {
                ScanEvent::Open {
                    name,
                    attrs,
                    self_closing,
                    start,
                    ..
                } => {
                    let in_blob = stack.iter().any(|tag| BLOB_TAGS.contains(&tag.as_str()));
                    if !in_blob {
                        let parent = stack.last().map(String::as_str);
                        if name == "AutomationEnvelope" && !self_closing {
                            env_start = Some(start);
                            env_dangling = false;
                        } else if env_start.is_some()
                            && name == "PointeeId"
                            && parent == Some("EnvelopeTarget")
                            && let Some(pid) =
                                attr_span(&attrs, "Value").and_then(|a| a.value.parse::<i64>().ok())
                            && removed_pointees.contains(&pid)
                        {
                            env_dangling = true;
                        }
                    }
                    if !self_closing {
                        stack.push(name);
                    }
                }
                ScanEvent::Close { name, end, .. } => {
                    let in_blob = stack
                        .iter()
                        .take(stack.len().saturating_sub(1))
                        .any(|tag| BLOB_TAGS.contains(&tag.as_str()));
                    stack.pop();
                    if !in_blob && name == "AutomationEnvelope" {
                        if let Some(start) = env_start.take()
                            && env_dangling
                        {
                            edits.push((start, end, String::new()));
                        }
                        env_dangling = false;
                    }
                }
            }
            Ok(())
        })?;

        if !edits.is_empty() {
            leaf.bytes = apply_edits(&leaf.bytes, &mut edits)?;
        }
    }
    Ok(())
}

/// Ensures every track's `<ClipSlotList><ClipSlot>` (or `GroupTrack` `<Slots><GroupTrackSlot>`)
/// count matches the merged tree's `<Scenes>` count. Leaves tracks that already match untouched.
pub(crate) fn reconcile_scenes_parity(tree: &mut Tree) -> Result<(), DawError> {
    let target_scenes = count_scenes(tree)?;
    if target_scenes == 0 {
        return Ok(());
    }

    for part in &mut tree.parts {
        if part.kind != PartKind::Track {
            continue;
        }
        match part.tag.as_deref() {
            Some("AudioTrack" | "MidiTrack") => {
                reconcile_slot_container(
                    part,
                    "ClipSlotList",
                    "MainSequencer",
                    "ClipSlot",
                    target_scenes,
                    render_empty_clip_slot,
                )?;
            }
            Some("GroupTrack") => {
                reconcile_slot_container(
                    part,
                    "Slots",
                    "GroupTrack",
                    "GroupTrackSlot",
                    target_scenes,
                    render_empty_group_slot,
                )?;
                reconcile_slot_container(
                    part,
                    "ClipSlotList",
                    "MainSequencer",
                    "GroupTrackSlot",
                    target_scenes,
                    render_empty_group_slot,
                )?;
            }
            _ => {}
        }
    }

    Ok(())
}

fn count_scenes(tree: &Tree) -> Result<usize, DawError> {
    let mut count = 0usize;
    let mut stack: Vec<String> = Vec::new();
    for part in &tree.parts {
        if part.kind != PartKind::Section || part.tag.as_deref() != Some("Scenes") {
            continue;
        }
        stack.clear();
        for leaf in &part.leaves {
            if leaf.kind == LeafKind::Blob {
                continue;
            }
            scan_xml_tags(&leaf.bytes, |ev| {
                match ev {
                    ScanEvent::Open {
                        name, self_closing, ..
                    } => {
                        if name == "Scene" && stack.last().map(String::as_str) == Some("Scenes") {
                            count += 1;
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
    Ok(count)
}

fn render_empty_clip_slot(id: usize) -> String {
    format!(
        concat!(
            "\t\t\t\t\t\t<ClipSlot Id=\"{id}\">\n",
            "\t\t\t\t\t\t\t<LomId Value=\"0\" />\n",
            "\t\t\t\t\t\t\t<ClipSlot>\n",
            "\t\t\t\t\t\t\t\t<Value />\n",
            "\t\t\t\t\t\t\t</ClipSlot>\n",
            "\t\t\t\t\t\t\t<HasStop Value=\"true\" />\n",
            "\t\t\t\t\t\t\t<NeedRefreeze Value=\"true\" />\n",
            "\t\t\t\t\t\t</ClipSlot>\n",
        ),
        id = id
    )
}

fn render_empty_group_slot(id: usize) -> String {
    format!(
        "\t\t\t\t\t\t<GroupTrackSlot Id=\"{id}\">\n\t\t\t\t\t\t\t<LomId Value=\"0\" />\n\t\t\t\t\t\t</GroupTrackSlot>\n"
    )
}

fn reconcile_slot_container(
    part: &mut Part,
    container_tag: &str,
    expected_parent: &str,
    slot_tag: &str,
    target_scenes: usize,
    render_slot: fn(usize) -> String,
) -> Result<(), DawError> {
    let mut stack: Vec<String> = Vec::new();
    for leaf in &mut part.leaves {
        if leaf.kind == LeafKind::Blob {
            continue;
        }
        let mut container_open: Option<(usize, usize, bool)> = None;
        let mut container_close_start: Option<usize> = None;
        let mut slot_spans: Vec<(usize, usize)> = Vec::new();
        let mut active_slot_start: Option<(usize, usize)> = None; // (depth, start)

        scan_xml_tags(&leaf.bytes, |ev| {
            match ev {
                ScanEvent::Open {
                    name,
                    self_closing,
                    start,
                    end,
                    ..
                } => {
                    let in_blob = stack.iter().any(|tag| BLOB_TAGS.contains(&tag.as_str()));
                    if !in_blob {
                        let parent = stack.last().map(String::as_str);
                        if name == container_tag
                            && parent == Some(expected_parent)
                            && container_open.is_none()
                        {
                            container_open = Some((start, end, self_closing));
                        } else if container_open.is_some()
                            && container_close_start.is_none()
                            && name == slot_tag
                            && parent == Some(container_tag)
                            && active_slot_start.is_none()
                        {
                            if self_closing {
                                slot_spans.push((start, end));
                            } else {
                                active_slot_start = Some((stack.len(), start));
                            }
                        }
                    }
                    if !self_closing {
                        stack.push(name);
                    }
                }
                ScanEvent::Close { name, start, end } => {
                    let in_blob = stack
                        .iter()
                        .take(stack.len().saturating_sub(1))
                        .any(|tag| BLOB_TAGS.contains(&tag.as_str()));
                    stack.pop();
                    if !in_blob {
                        if let Some((slot_depth, slot_start)) = active_slot_start
                            && name == slot_tag
                            && stack.len() == slot_depth
                        {
                            slot_spans.push((slot_start, end));
                            active_slot_start = None;
                        } else if name == container_tag
                            && stack.last().map(String::as_str) == Some(expected_parent)
                            && container_open.is_some()
                            && container_close_start.is_none()
                        {
                            container_close_start = Some(start);
                        }
                    }
                }
            }
            Ok(())
        })?;

        let Some((open_start, open_end, is_self_closing)) = container_open else {
            continue;
        };
        if slot_spans.len() == target_scenes {
            return Ok(());
        }

        let mut edits: Vec<(usize, usize, String)> = Vec::new();
        if is_self_closing {
            let mut block = format!("<{container_tag}>\n");
            for i in 0..target_scenes {
                block.push_str(&render_slot(i));
            }
            let _ = write!(block, "\t\t\t\t\t</{container_tag}>");
            edits.push((open_start, open_end, block));
        } else if let Some(close_start) = container_close_start {
            if slot_spans.len() < target_scenes {
                let mut added = String::new();
                for i in slot_spans.len()..target_scenes {
                    added.push_str(&render_slot(i));
                }
                edits.push((close_start, close_start, added));
            } else {
                for &(s, e) in &slot_spans[target_scenes..] {
                    edits.push((s, e, String::new()));
                }
            }
        }

        if !edits.is_empty() {
            leaf.bytes = apply_edits(&leaf.bytes, &mut edits)?;
        }
        return Ok(());
    }
    Ok(())
}
