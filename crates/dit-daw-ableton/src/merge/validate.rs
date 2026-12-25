//! Post-merge XML well-formedness and Ableton Live semantic invariant validator.
//!
//! Verifies every invariant proven against real Ableton Live 13 sets before returning
//! `MergeOutcome::Clean`:
//! - `Ableton::split` + `join` round-trip and `Ableton::parse` succeed cleanly
//! - XML tag stack balance (preserving stack inside `BLOB_TAGS`)
//! - Zero duplicate PointeeIds across `Pointee`, `*AutomationTarget`, `*ModulationTarget`, and `ControllerTargets.*`
//! - `<LiveSet><NextPointeeId>` strictly greater than `max(PointeeId)`
//! - Unique Track IDs, `ReturnTrack`s last, flat and nested `GroupTrack` contiguity
//! - `<SendsPre>` / `<TrackSendHolder>` parity with `ReturnTrack` count
//! - `<Scenes>` / `<ClipSlotList>` / `<GroupTrackSlot>` parity
//! - `EnvelopeTarget/PointeeId` resolution within owning track / section track
//! - Cross-track routing target resolution (including `<Routable>` SideChain) with no self-loops
//! - Container-local uniqueness for `<Devices>`, `<ArrangerAutomation><Events>`, and `<MidiClip>` `NoteId` / `NoteIdGenerator/NextId`

use std::collections::HashSet;

use dit_core::{DawError, join};
use quick_xml::Reader;
use quick_xml::events::{BytesStart, Event};

use crate::xml_scan::BLOB_TAGS;

use super::xml::{
    ROUTING_PARENT_TAGS, ROUTING_TRACK_RE, SECTION_TRACK_TAGS, TRACK_TAGS, is_pointee_def_tag,
};

fn quick_attr(e: &BytesStart<'_>, wanted: &str) -> Option<String> {
    e.attributes().flatten().find_map(|a| {
        if a.key.as_ref() == wanted {
            Some(a.value.into_owned())
        } else {
            None
        }
    })
}

fn malformed(msg: impl Into<String>) -> DawError {
    DawError::Malformed(format!("merged set failed invariant check: {}", msg.into()))
}

#[derive(Clone)]
struct TrackAudit {
    kind: String,
    id: i64,
    group_id: Option<i64>,
    pointees: HashSet<i64>,
    automation_env_refs: Vec<i64>,
    clip_env_refs: Vec<i64>,
    routing_refs: Vec<(String, i64)>,
    send_holders: Option<usize>,
    main_clip_slots: Option<usize>,
    group_slots: Option<usize>,
}

#[derive(Clone)]
struct SectionTrackAudit {
    kind: String,
    pointees: HashSet<i64>,
    automation_env_refs: Vec<i64>,
}

struct AuditState<'a> {
    next_pointee_id: &'a mut Option<i64>,
    all_pointees: &'a mut HashSet<i64>,
    max_pointee_id: &'a mut i64,
    current_track: &'a mut Option<TrackAudit>,
    current_section_track: &'a mut Option<SectionTrackAudit>,
    device_scopes: &'a mut Vec<HashSet<i64>>,
    current_arr_clips: &'a mut Option<HashSet<i64>>,
    current_clip_notes: &'a mut Option<(HashSet<i64>, Vec<i64>, Option<i64>)>,
    in_clip_envelope: &'a mut bool,
    in_track_envelope: &'a mut bool,
    sends_pre_count: &'a mut Option<usize>,
    scenes_count: &'a mut Option<usize>,
}

impl AuditState<'_> {
    fn on_open(
        &mut self,
        name: &str,
        e: &BytesStart<'_>,
        self_closing: bool,
        stack: &[String],
    ) -> Result<(), DawError> {
        if stack.iter().any(|tag| BLOB_TAGS.contains(&tag.as_str())) {
            return Ok(());
        }

        let parent = stack.last().map(String::as_str);
        let grand_parent = stack
            .len()
            .checked_sub(2)
            .and_then(|i| stack.get(i))
            .map(String::as_str);

        if name == "NextPointeeId"
            && parent == Some("LiveSet")
            && let Some(val) = quick_attr(e, "Value").and_then(|v| v.parse::<i64>().ok())
        {
            *self.next_pointee_id = Some(val);
        }

        if name == "SendsPre" && parent == Some("LiveSet") {
            *self.sends_pre_count = Some(0);
        } else if name == "SendPreBool"
            && parent == Some("SendsPre")
            && grand_parent == Some("LiveSet")
            && let Some(count) = self.sends_pre_count.as_mut()
        {
            *count += 1;
        }

        if name == "Scenes" && parent == Some("LiveSet") {
            *self.scenes_count = Some(0);
        } else if name == "Scene"
            && parent == Some("Scenes")
            && grand_parent == Some("LiveSet")
            && let Some(count) = self.scenes_count.as_mut()
        {
            *count += 1;
        }

        if stack.len() == 3
            && stack[0] == "Ableton"
            && stack[1] == "LiveSet"
            && stack[2] == "Tracks"
            && TRACK_TAGS.contains(&name)
            && !self_closing
        {
            let id = quick_attr(e, "Id")
                .and_then(|v| v.parse::<i64>().ok())
                .ok_or_else(|| malformed(format!("track <{name}> missing integer Id")))?;
            *self.current_track = Some(TrackAudit {
                kind: name.to_owned(),
                id,
                group_id: None,
                pointees: HashSet::new(),
                automation_env_refs: Vec::new(),
                clip_env_refs: Vec::new(),
                routing_refs: Vec::new(),
                send_holders: None,
                main_clip_slots: None,
                group_slots: None,
            });
        }

        if stack.len() == 2
            && stack[0] == "Ableton"
            && stack[1] == "LiveSet"
            && SECTION_TRACK_TAGS.contains(&name)
            && !self_closing
        {
            *self.current_section_track = Some(SectionTrackAudit {
                kind: name.to_owned(),
                pointees: HashSet::new(),
                automation_env_refs: Vec::new(),
            });
        }

        if is_pointee_def_tag(name)
            && let Some(id) = quick_attr(e, "Id").and_then(|v| v.parse::<i64>().ok())
        {
            if !self.all_pointees.insert(id) {
                return Err(malformed(format!("duplicate PointeeId {id} on <{name}>")));
            }
            *self.max_pointee_id = (*self.max_pointee_id).max(id);
            if let Some(track) = self.current_track.as_mut() {
                track.pointees.insert(id);
            }
            if let Some(st) = self.current_section_track.as_mut() {
                st.pointees.insert(id);
            }
        }

        if name == "TrackGroupId"
            && stack.len() == 4
            && let Some(track) = self.current_track.as_mut()
            && let Some(gid) = quick_attr(e, "Value").and_then(|v| v.parse::<i64>().ok())
            && gid >= 0
        {
            track.group_id = Some(gid);
        }

        if let Some(track) = self.current_track.as_mut() {
            if name == "Sends" && parent == Some("Mixer") && grand_parent == Some("DeviceChain") {
                track.send_holders = Some(0);
            } else if name == "TrackSendHolder"
                && parent == Some("Sends")
                && grand_parent == Some("Mixer")
                && let Some(c) = track.send_holders.as_mut()
            {
                *c += 1;
            }

            if name == "ClipSlotList"
                && parent == Some("MainSequencer")
                && track.kind != "GroupTrack"
            {
                track.main_clip_slots = Some(0);
            } else if name == "ClipSlot"
                && parent == Some("ClipSlotList")
                && grand_parent == Some("MainSequencer")
                && let Some(c) = track.main_clip_slots.as_mut()
            {
                *c += 1;
            }

            if name == "Slots" && stack.len() == 4 && track.kind == "GroupTrack" {
                track.group_slots = Some(0);
            } else if name == "GroupTrackSlot"
                && parent == Some("Slots")
                && stack.len() == 5
                && let Some(c) = track.group_slots.as_mut()
            {
                *c += 1;
            }
        }

        if name == "Target"
            && parent.is_some_and(|p| ROUTING_PARENT_TAGS.contains(&p))
            && let Some(track) = self.current_track.as_mut()
            && let Some(val) = quick_attr(e, "Value")
            && let Some(caps) = ROUTING_TRACK_RE.captures(&val)
            && let Ok(target_tid) = caps[2].parse::<i64>()
        {
            track.routing_refs.push((val, target_tid));
        }

        if name == "AutomationEnvelope" && !self_closing {
            *self.in_track_envelope = true;
        }
        if name == "ClipEnvelope" && !self_closing {
            *self.in_clip_envelope = true;
        }
        if name == "PointeeId"
            && parent == Some("EnvelopeTarget")
            && let Some(pid) = quick_attr(e, "Value").and_then(|v| v.parse::<i64>().ok())
            && pid > 0
        {
            if let Some(track) = self.current_track.as_mut() {
                if *self.in_clip_envelope {
                    track.clip_env_refs.push(pid);
                } else if *self.in_track_envelope {
                    track.automation_env_refs.push(pid);
                }
            } else if let Some(st) = self.current_section_track.as_mut()
                && *self.in_track_envelope
            {
                st.automation_env_refs.push(pid);
            }
        }

        if name == "Devices" && !self_closing {
            self.device_scopes.push(HashSet::new());
        } else if parent == Some("Devices")
            && let Some(devs) = self.device_scopes.last_mut()
            && let Some(id) = quick_attr(e, "Id").and_then(|v| v.parse::<i64>().ok())
            && !devs.insert(id)
        {
            return Err(malformed(format!(
                "duplicate device Id {id} inside <Devices>"
            )));
        }

        if name == "Events" && parent == Some("ArrangerAutomation") && !self_closing {
            *self.current_arr_clips = Some(HashSet::new());
        } else if matches!(name, "MidiClip" | "AudioClip")
            && parent == Some("Events")
            && grand_parent == Some("ArrangerAutomation")
            && let Some(clips) = self.current_arr_clips.as_mut()
            && let Some(id) = quick_attr(e, "Id").and_then(|v| v.parse::<i64>().ok())
            && !clips.insert(id)
        {
            return Err(malformed(format!(
                "duplicate arrangement clip Id {id} inside <Events>"
            )));
        }

        if name == "MidiClip" && !self_closing {
            *self.current_clip_notes = Some((HashSet::new(), Vec::new(), None));
        } else if let Some((notes, per_note_refs, next_id)) = self.current_clip_notes.as_mut() {
            if name == "MidiNoteEvent"
                && let Some(nid) = quick_attr(e, "NoteId").and_then(|v| v.parse::<i64>().ok())
                && !notes.insert(nid)
            {
                return Err(malformed(format!(
                    "duplicate MidiNoteEvent NoteId {nid} inside <MidiClip>"
                )));
            }
            if name == "PerNoteEventList"
                && let Some(nid) = quick_attr(e, "NoteId").and_then(|v| v.parse::<i64>().ok())
            {
                per_note_refs.push(nid);
            }
            if name == "NextId"
                && parent == Some("NoteIdGenerator")
                && let Some(v) = quick_attr(e, "Value").and_then(|v| v.parse::<i64>().ok())
            {
                *next_id = Some(v);
            }
        }

        Ok(())
    }
}

pub(crate) fn validate_merged_xml(xml: &[u8]) -> Result<(), DawError> {
    let tree = crate::split::split(xml)?;
    if join(&tree) != xml {
        return Err(malformed("join(split(xml)) != xml"));
    }
    let _meta = crate::parse::parse(xml)?;

    let mut reader = Reader::from_reader(xml);
    let mut buf = Vec::new();
    let mut stack: Vec<String> = Vec::new();

    let mut next_pointee_id: Option<i64> = None;
    let mut all_pointees: HashSet<i64> = HashSet::new();
    let mut max_pointee_id: i64 = 0;

    let mut tracks: Vec<TrackAudit> = Vec::new();
    let mut current_track: Option<TrackAudit> = None;
    let mut section_tracks: Vec<SectionTrackAudit> = Vec::new();
    let mut current_section_track: Option<SectionTrackAudit> = None;

    let mut device_scopes: Vec<HashSet<i64>> = Vec::new();
    let mut current_arr_clips: Option<HashSet<i64>> = None;
    let mut current_clip_notes: Option<(HashSet<i64>, Vec<i64>, Option<i64>)> = None;
    let mut in_clip_envelope = false;
    let mut in_track_envelope = false;
    let mut sends_pre_count: Option<usize> = None;
    let mut scenes_count: Option<usize> = None;

    let mut ctx = AuditState {
        next_pointee_id: &mut next_pointee_id,
        all_pointees: &mut all_pointees,
        max_pointee_id: &mut max_pointee_id,
        current_track: &mut current_track,
        current_section_track: &mut current_section_track,
        device_scopes: &mut device_scopes,
        current_arr_clips: &mut current_arr_clips,
        current_clip_notes: &mut current_clip_notes,
        in_clip_envelope: &mut in_clip_envelope,
        in_track_envelope: &mut in_track_envelope,
        sends_pre_count: &mut sends_pre_count,
        scenes_count: &mut scenes_count,
    };

    loop {
        match reader.read_event_into(&mut buf) {
            Ok(Event::Start(e)) => {
                let name = e.name().as_ref().to_owned();
                ctx.on_open(&name, &e, false, &stack)?;
                stack.push(name);
            }
            Ok(Event::Empty(e)) => {
                let name = e.name().as_ref().to_owned();
                ctx.on_open(&name, &e, true, &stack)?;
            }
            Ok(Event::End(e)) => {
                let name = e.name().as_ref().to_owned();
                let popped = stack.pop();
                if popped.as_deref() != Some(name.as_str()) {
                    return Err(malformed(format!(
                        "mismatched closing tag </{name}> (expected {popped:?})"
                    )));
                }
                let in_blob = stack.iter().any(|tag| BLOB_TAGS.contains(&tag.as_str()));
                if !in_blob {
                    if name == "Devices" {
                        ctx.device_scopes.pop();
                    }
                    if name == "Events"
                        && stack.last().map(String::as_str) == Some("ArrangerAutomation")
                    {
                        *ctx.current_arr_clips = None;
                    }
                    if name == "AutomationEnvelope" {
                        *ctx.in_track_envelope = false;
                    }
                    if name == "ClipEnvelope" {
                        *ctx.in_clip_envelope = false;
                    }
                    if name == "MidiClip"
                        && let Some((notes, per_note_refs, next_id)) = ctx.current_clip_notes.take()
                    {
                        for r in per_note_refs {
                            if !notes.contains(&r) {
                                return Err(malformed(format!(
                                    "PerNoteEventList references missing NoteId {r}"
                                )));
                            }
                        }
                        if let Some(&max_n) = notes.iter().max()
                            && let Some(gen_next) = next_id
                            && gen_next <= max_n
                        {
                            return Err(malformed(format!(
                                "NoteIdGenerator/NextId ({gen_next}) <= max NoteId ({max_n})"
                            )));
                        }
                    }
                    if stack.len() == 3
                        && stack[0] == "Ableton"
                        && stack[1] == "LiveSet"
                        && stack[2] == "Tracks"
                        && TRACK_TAGS.contains(&name.as_str())
                        && let Some(t) = ctx.current_track.take()
                    {
                        tracks.push(t);
                    }
                    if stack.len() == 2
                        && stack[0] == "Ableton"
                        && stack[1] == "LiveSet"
                        && SECTION_TRACK_TAGS.contains(&name.as_str())
                        && let Some(st) = ctx.current_section_track.take()
                    {
                        section_tracks.push(st);
                    }
                }
            }
            Ok(Event::Eof) => break,
            Err(e) => return Err(malformed(format!("XML parse error: {e}"))),
            _ => {}
        }
        buf.clear();
    }

    if !stack.is_empty() {
        return Err(malformed(format!("unclosed tags: {stack:?}")));
    }

    if let Some(next_pointee) = next_pointee_id {
        if !all_pointees.is_empty() && next_pointee <= max_pointee_id {
            return Err(malformed(format!(
                "NextPointeeId ({next_pointee}) <= max PointeeId ({max_pointee_id})"
            )));
        }
    } else if !all_pointees.is_empty() {
        return Err(malformed("missing <NextPointeeId>"));
    }

    let mut track_ids = HashSet::new();
    let mut group_ids = HashSet::new();
    let mut saw_return = false;
    let mut return_tracks = 0usize;
    for t in &tracks {
        if !track_ids.insert(t.id) {
            return Err(malformed(format!("duplicate Track Id {}", t.id)));
        }
        if t.kind == "GroupTrack" {
            group_ids.insert(t.id);
        }
        if t.kind == "ReturnTrack" {
            saw_return = true;
            return_tracks += 1;
        } else if saw_return {
            return Err(malformed(format!(
                "non-ReturnTrack {} Id={} appears after a ReturnTrack",
                t.kind, t.id
            )));
        }
    }

    if let Some(sends_pre) = sends_pre_count
        && sends_pre != return_tracks
    {
        return Err(malformed(format!(
            "SendsPre has {sends_pre} SendPreBool(s), expected {return_tracks}"
        )));
    }
    for t in &tracks {
        if t.kind != "ReturnTrack"
            && let Some(sends) = t.send_holders
            && sends != return_tracks
        {
            return Err(malformed(format!(
                "Track {} has {sends} TrackSendHolder(s), expected {return_tracks}",
                t.id
            )));
        }
    }

    let scenes = scenes_count.unwrap_or(0);
    if scenes > 0 {
        for t in &tracks {
            if let Some(slots) = t.main_clip_slots
                && slots != scenes
            {
                return Err(malformed(format!(
                    "Track {} MainSequencer has {slots} ClipSlot(s), expected {scenes}",
                    t.id
                )));
            }
            if let Some(gslots) = t.group_slots
                && gslots != scenes
            {
                return Err(malformed(format!(
                    "GroupTrack {} has {gslots} GroupTrackSlot(s), expected {scenes}",
                    t.id
                )));
            }
        }
    }

    let mut closed_groups: HashSet<i64> = HashSet::new();
    let mut group_stack: Vec<i64> = Vec::new();
    for t in &tracks {
        if let Some(gid) = t.group_id {
            if !group_ids.contains(&gid) {
                return Err(malformed(format!(
                    "Track {} references nonexistent GroupTrack {gid}",
                    t.id
                )));
            }
            if closed_groups.contains(&gid) {
                return Err(malformed(format!(
                    "Track {} in group {gid} is non-contiguous with its GroupTrack",
                    t.id
                )));
            }
            while let Some(&top) = group_stack.last() {
                if top == gid {
                    break;
                }
                group_stack.pop();
                closed_groups.insert(top);
            }
            if group_stack.last() != Some(&gid) {
                return Err(malformed(format!(
                    "Track {} has TrackGroupId {gid} before GroupTrack {gid} opened",
                    t.id
                )));
            }
        } else {
            for g in group_stack.drain(..) {
                closed_groups.insert(g);
            }
        }
        if t.kind == "GroupTrack" {
            group_stack.push(t.id);
        }
    }

    for t in &tracks {
        for &pid in &t.automation_env_refs {
            if !all_pointees.contains(&pid) || !t.pointees.contains(&pid) {
                return Err(malformed(format!(
                    "Track {} AutomationEnvelope references invalid PointeeId {pid}",
                    t.id
                )));
            }
        }
        for &pid in &t.clip_env_refs {
            if !all_pointees.contains(&pid) || !t.pointees.contains(&pid) {
                return Err(malformed(format!(
                    "Track {} ClipEnvelope references invalid PointeeId {pid}",
                    t.id
                )));
            }
        }
        for (raw, target_tid) in &t.routing_refs {
            if !track_ids.contains(target_tid) {
                return Err(malformed(format!(
                    "Track {} routing '{raw}' references missing Track Id {target_tid}",
                    t.id
                )));
            }
            if *target_tid == t.id {
                return Err(malformed(format!(
                    "Track {} routing '{raw}' forms a self-loop",
                    t.id
                )));
            }
        }
    }

    for st in &section_tracks {
        for &pid in &st.automation_env_refs {
            if !all_pointees.contains(&pid) || !st.pointees.contains(&pid) {
                return Err(malformed(format!(
                    "{} AutomationEnvelope references invalid PointeeId {pid}",
                    st.kind
                )));
            }
        }
    }

    Ok(())
}
