//! Single-pass XML snapshot parser for Ableton Live tracks, sections, clips, devices, and locators.

use std::collections::{BTreeMap, HashMap};
use std::path::Path;

use quick_xml::events::{BytesStart, Event};
use quick_xml::{Reader, XmlVersion};

use super::format::clean_param_name;
use crate::parse::device_element_name;

/// Elements whose direct `<Devices>` children are not walked into: rack branches hold nested chains whose
/// combined changes are summarized at the rack level instead.
const RACKS: [&str; 4] = [
    "InstrumentGroupDevice",
    "AudioEffectGroupDevice",
    "MidiEffectGroupDevice",
    "DrumGroupDevice",
];

/// Third-party plugin host elements whose display name lives in a nested `*PluginInfo/Name`.
const PLUGIN_HOSTS: [&str; 3] = ["PluginDevice", "AuPluginDevice", "VstPluginDevice"];

/// Parameter tags inside a device that are bookkeeping/view metadata rather than musical controls.
const IGNORED_PARAMS: [&str; 12] = [
    "On",
    "LomId",
    "LomIdView",
    "IsExpanded",
    "IsFolded",
    "ViewStateSesstionTrackWidth",
    "AutomationTarget",
    "ModulationTarget",
    "MidiControllerRange",
    "Manual",
    "OverwriteProtectionNumber",
    "LastPresetRef",
];

/// Deterministic 64-bit FNV-1a hasher for comparing XML subtrees (MIDI notes, audio clip edits, automation, racks).
#[derive(Clone, Copy)]
struct Hasher(u64);

impl Default for Hasher {
    fn default() -> Self {
        Hasher(0xcbf2_9ce4_8422_2325)
    }
}

impl Hasher {
    fn write(&mut self, bytes: &[u8]) {
        for &byte in bytes {
            self.0 ^= u64::from(byte);
            self.0 = self.0.wrapping_mul(0x0100_0000_01b3);
        }
    }

    fn tag(&mut self, tag: &str) {
        self.write(&[0xff]);
        self.write(tag.as_bytes());
    }

    fn kv(&mut self, k: &str, v: &str) {
        self.write(&[0xfe]);
        self.write(k.as_bytes());
        self.write(b"=");
        self.write(v.as_bytes());
    }

    fn finish(self) -> u64 {
        self.0
    }
}

#[derive(Default)]
pub(super) struct MixerSnapshot {
    pub(super) volume: Option<f64>,
    pub(super) pan: Option<f64>,
    pub(super) speaker: Option<bool>,
    pub(super) sends: BTreeMap<String, f64>,
}

#[derive(Clone, PartialEq, Eq)]
pub(super) struct DeviceSnapshot {
    pub(super) id: String,
    pub(super) tag: String,
    pub(super) name: String,
    pub(super) is_plugin: bool,
    pub(super) on: Option<bool>,
    pub(super) params: BTreeMap<String, String>,
    pub(super) blobs: Vec<String>,
    pub(super) rack_hash: Option<u64>,
}

#[derive(Clone, Copy, PartialEq, Eq, Hash)]
pub(super) enum ClipKind {
    Audio,
    Midi,
}

#[derive(Clone, Default)]
pub(super) struct MidiSummary {
    pub(super) note_count: usize,
    pub(super) min_key: Option<u8>,
    pub(super) max_key: Option<u8>,
    pub(super) max_polyphony: usize,
}

#[derive(Clone)]
pub(super) struct ClipSnapshot {
    pub(super) kind: ClipKind,
    pub(super) id: String,
    pub(super) name: String,
    pub(super) sample_name: Option<String>,
    pub(super) start: Option<f64>,
    pub(super) end: Option<f64>,
    pub(super) disabled: Option<bool>,
    pub(super) content_hash: u64,
    pub(super) midi: MidiSummary,
}

#[derive(Default)]
pub(super) struct PartSnapshot {
    pub(super) mixer: MixerSnapshot,
    pub(super) frozen: Option<bool>,
    pub(super) routing_in: Option<String>,
    pub(super) routing_out: Option<String>,
    pub(super) devices: Vec<DeviceSnapshot>,
    pub(super) clips: Vec<ClipSnapshot>,
    /// Automation envelopes keyed by `PointeeId`, holding a hash of their event points.
    pub(super) envelopes: BTreeMap<String, u64>,
    /// Mapping from `AutomationTarget Id` to a human-readable parameter label (e.g. `Volume`, `Auto Filter Frequency`).
    pub(super) automation_targets: HashMap<String, String>,
}

struct OpenDevice {
    depth: usize,
    snapshot: DeviceSnapshot,
    pub(super) is_plugin: bool,
    in_plugin_info: Option<usize>,
    rack_hasher: Option<Hasher>,
    /// Inside `<PluginFloatParameter>`: its human-readable parameter name.
    plugin_param_name: Option<String>,
    plugin_param_depth: Option<usize>,
    /// Inside a device blob element (`ProcessorState`, `ControllerState`, `Buffer`).
    in_blob: bool,
}

struct OpenClip {
    depth: usize,
    snapshot: ClipSnapshot,
    hasher: Hasher,
    in_notes: Option<usize>,
    /// Inside `<SourceContext>` within an `<AudioClip>` — skipped so stale browser/origin paths
    /// do not shadow the clip's own `<SampleRef><FileRef>`.
    in_source_context: Option<usize>,
    current_key: Option<u8>,
    /// Pending note onset buckets within the current `<KeyTrack>` (since `<MidiKey>` often follows `<Notes>`).
    pending_key_onsets: Vec<i64>,
    /// All quantized onset buckets across the clip (`bucket -> simultaneous note count`).
    onset_counts: HashMap<i64, usize>,
}

struct OpenEnvelope {
    depth: usize,
    pointee_id: Option<String>,
    hasher: Hasher,
}

fn attr(e: &BytesStart<'_>, wanted: &str) -> Option<String> {
    for item in e.attributes().flatten() {
        if item.key.as_ref() == wanted {
            return item
                .normalized_value(XmlVersion::default())
                .ok()
                .map(std::borrow::Cow::into_owned);
        }
    }
    None
}

fn parse_bool(s: &str) -> Option<bool> {
    match s {
        "true" => Some(true),
        "false" => Some(false),
        _ => None,
    }
}

fn file_name_only(path: &str) -> Option<String> {
    let normalized = path.replace('\\', "/");
    Path::new(&normalized)
        .file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .filter(|n| !n.is_empty())
}

/// Extracts arrangement locators `(beat_time, name)` from non-track/non-section gap XML bytes.
pub(crate) fn extract_locators(gap_xml: &[u8]) -> Vec<(f64, String)> {
    let mut reader = Reader::from_reader(gap_xml);
    let mut buf = Vec::new();
    let mut in_locator = false;
    let mut time: Option<f64> = None;
    let mut name: Option<String> = None;
    let mut locators = Vec::new();

    loop {
        match reader.read_event_into(&mut buf) {
            Ok(Event::Start(e)) => {
                if e.name().as_ref() == "Locator" {
                    in_locator = true;
                    time = None;
                    name = None;
                } else if in_locator {
                    match e.name().as_ref() {
                        "Time" => time = attr(&e, "Value").and_then(|v| v.parse::<f64>().ok()),
                        "Name" => name = attr(&e, "Value"),
                        _ => {}
                    }
                }
            }
            Ok(Event::Empty(e)) => {
                if in_locator {
                    match e.name().as_ref() {
                        "Time" => time = attr(&e, "Value").and_then(|v| v.parse::<f64>().ok()),
                        "Name" => name = attr(&e, "Value"),
                        _ => {}
                    }
                }
            }
            Ok(Event::End(e)) => {
                if e.name().as_ref() == "Locator" && in_locator {
                    if let (Some(t), Some(n)) = (time.take(), name.take()) {
                        let trimmed = n.trim();
                        if !trimmed.is_empty() {
                            locators.push((t, trimmed.to_string()));
                        }
                    }
                    in_locator = false;
                }
            }
            Ok(Event::Eof) | Err(_) => break,
            _ => {}
        }
        buf.clear();
    }

    locators.sort_by(|a, b| a.0.total_cmp(&b.0));
    locators
}

pub(super) fn parse_part(xml: &[u8]) -> PartSnapshot {
    let mut reader = Reader::from_reader(xml);
    let mut buf = Vec::new();
    let mut stack: Vec<String> = Vec::new();
    let mut out = PartSnapshot::default();

    let mut mixer_depth: Option<usize> = None;
    let mut send_holder: Option<(usize, String)> = None;
    let mut devices_depth: Option<usize> = None;
    let mut open_device: Option<OpenDevice> = None;
    let mut open_clip: Option<OpenClip> = None;
    let mut automation_depth: Option<usize> = None;
    let mut open_envelope: Option<OpenEnvelope> = None;

    loop {
        match reader.read_event_into(&mut buf) {
            Ok(Event::Start(e)) => {
                let name = e.name().as_ref().to_owned();
                stack.push(name.clone());
                let depth = stack.len();
                handle_open(
                    &name,
                    &e,
                    depth,
                    &stack,
                    &mut out,
                    &mut mixer_depth,
                    &mut send_holder,
                    &mut devices_depth,
                    &mut open_device,
                    &mut open_clip,
                    &mut automation_depth,
                    &mut open_envelope,
                );
            }
            Ok(Event::Empty(e)) => {
                let name = e.name().as_ref().to_owned();
                stack.push(name.clone());
                let depth = stack.len();
                handle_open(
                    &name,
                    &e,
                    depth,
                    &stack,
                    &mut out,
                    &mut mixer_depth,
                    &mut send_holder,
                    &mut devices_depth,
                    &mut open_device,
                    &mut open_clip,
                    &mut automation_depth,
                    &mut open_envelope,
                );
                handle_close(
                    &name,
                    depth,
                    &mut out,
                    &mut mixer_depth,
                    &mut send_holder,
                    &mut devices_depth,
                    &mut open_device,
                    &mut open_clip,
                    &mut automation_depth,
                    &mut open_envelope,
                );
                stack.pop();
            }
            Ok(Event::Text(e)) => {
                if let Some(dev) = open_device.as_mut()
                    && dev.in_blob
                {
                    let trimmed = e.as_ref().trim();
                    if !trimmed.is_empty() {
                        dev.snapshot.blobs.push(trimmed.to_owned());
                    }
                }
            }
            Ok(Event::End(e)) => {
                let name = e.name().as_ref().to_owned();
                let depth = stack.len();
                handle_close(
                    &name,
                    depth,
                    &mut out,
                    &mut mixer_depth,
                    &mut send_holder,
                    &mut devices_depth,
                    &mut open_device,
                    &mut open_clip,
                    &mut automation_depth,
                    &mut open_envelope,
                );
                stack.pop();
            }
            Ok(Event::Eof) | Err(_) => break,
            _ => {}
        }
        buf.clear();
    }

    out
}

#[allow(clippy::too_many_arguments)]
fn handle_open(
    name: &str,
    e: &BytesStart<'_>,
    depth: usize,
    stack: &[String],
    out: &mut PartSnapshot,
    mixer_depth: &mut Option<usize>,
    send_holder: &mut Option<(usize, String)>,
    devices_depth: &mut Option<usize>,
    open_device: &mut Option<OpenDevice>,
    open_clip: &mut Option<OpenClip>,
    automation_depth: &mut Option<usize>,
    open_envelope: &mut Option<OpenEnvelope>,
) {
    let parent = stack
        .len()
        .checked_sub(2)
        .and_then(|idx| stack.get(idx))
        .map(String::as_str);

    // Track-level freeze and routing.
    if depth == 2 && name == "Freeze" {
        out.frozen = attr(e, "Value").as_deref().and_then(parse_bool);
    }
    if depth == 3 && name == "Target" {
        match parent {
            Some("AudioInputRouting" | "MidiInputRouting") => {
                out.routing_in = attr(e, "Value");
            }
            Some("AudioOutputRouting" | "MidiOutputRouting") => {
                out.routing_out = attr(e, "Value");
            }
            _ => {}
        }
    }

    // Track automation envelopes (outside clips), keyed by PointeeId.
    if open_clip.is_none() && automation_depth.is_none() && name == "AutomationEnvelopes" {
        *automation_depth = Some(depth);
    } else if automation_depth.is_some() {
        if open_envelope.is_none() && name == "AutomationEnvelope" {
            *open_envelope = Some(OpenEnvelope {
                depth,
                pointee_id: None,
                hasher: Hasher::default(),
            });
        } else if let Some(env) = open_envelope.as_mut() {
            if name == "PointeeId" {
                env.pointee_id = attr(e, "Value");
            } else if matches!(name, "FloatEvent" | "BoolEvent" | "EnumEvent" | "IntEvent") {
                env.hasher.tag(name);
                for item in e.attributes().flatten() {
                    let key = item.key.as_ref();
                    if key == "Id" {
                        continue;
                    }
                    if let Ok(val) = item.normalized_value(XmlVersion::default()) {
                        env.hasher.kv(key, &val);
                    }
                }
            }
        }
    }

    // Record AutomationTarget Ids inside the mixer or devices so changed envelopes resolve to readable names.
    if name == "AutomationTarget"
        && let Some(target_id) = attr(e, "Id")
        && let Some(label) = automation_target_label(
            stack,
            *mixer_depth,
            send_holder.as_ref(),
            open_device.as_ref(),
        )
    {
        out.automation_targets.insert(target_id, label);
    }

    // Mixer (only the track's own Mixer, never one inside a rack).
    if open_device.is_none() && mixer_depth.is_none() && name == "Mixer" {
        *mixer_depth = Some(depth);
    } else if let Some(md) = *mixer_depth {
        if name == "TrackSendHolder" && send_holder.is_none() {
            if let Some(id) = attr(e, "Id") {
                *send_holder = Some((depth, id));
            }
        } else if name == "Manual"
            && let Some(val) = attr(e, "Value")
        {
            if let Some((_, send_id)) = send_holder.as_ref()
                && parent == Some("Send")
            {
                if let Ok(v) = val.parse::<f64>() {
                    out.mixer.sends.insert(send_id.clone(), v);
                }
            } else if depth == md + 2 {
                match parent {
                    Some("Volume") => out.mixer.volume = val.parse::<f64>().ok(),
                    Some("Pan") => out.mixer.pan = val.parse::<f64>().ok(),
                    Some("Speaker") => out.mixer.speaker = parse_bool(&val),
                    _ => {}
                }
            }
        }
    }

    // Top-level device chain.
    if open_device.is_none() && devices_depth.is_none() && name == "Devices" {
        *devices_depth = Some(depth);
    } else if let Some(dd) = *devices_depth
        && open_device.is_none()
        && depth == dd + 1
        && let Some(id) = attr(e, "Id")
    {
        let is_plugin = PLUGIN_HOSTS.contains(&name);
        let is_rack = RACKS.contains(&name);
        let display = if is_plugin {
            String::new()
        } else {
            device_element_name(name)
        };
        *open_device = Some(OpenDevice {
            depth,
            snapshot: DeviceSnapshot {
                id,
                tag: name.to_owned(),
                name: display,
                is_plugin,
                on: None,
                params: BTreeMap::new(),
                blobs: Vec::new(),
                rack_hash: None,
            },
            is_plugin,
            in_plugin_info: None,
            rack_hasher: is_rack.then(Hasher::default),
            plugin_param_name: None,
            plugin_param_depth: None,
            in_blob: false,
        });
    } else if let Some(dev) = open_device.as_mut() {
        if let Some(hasher) = dev.rack_hasher.as_mut()
            && matches!(name, "Manual" | "ProcessorState" | "ControllerState")
        {
            hasher.tag(parent.unwrap_or(name));
            if let Some(val) = attr(e, "Value") {
                hasher.kv("V", &val);
            }
        }
        if matches!(name, "ProcessorState" | "ControllerState" | "Buffer") {
            dev.in_blob = true;
        }
        if dev.is_plugin
            && dev.in_plugin_info.is_none()
            && matches!(name, "Vst3PluginInfo" | "VstPluginInfo" | "AuPluginInfo")
        {
            dev.in_plugin_info = Some(depth);
        } else if dev.in_plugin_info.is_some_and(|d| depth == d + 1)
            && matches!(name, "Name" | "PlugName")
            && let Some(val) = attr(e, "Value")
            && !val.is_empty()
        {
            dev.snapshot.name = val;
        }

        if name == "PluginFloatParameter" && dev.plugin_param_depth.is_none() {
            dev.plugin_param_depth = Some(depth);
            dev.plugin_param_name = None;
        } else if dev.plugin_param_depth.is_some()
            && name == "ParameterName"
            && let Some(val) = attr(e, "Value")
        {
            dev.plugin_param_name = Some(val);
        }

        if name == "Manual"
            && let Some(val) = attr(e, "Value")
        {
            if depth == dev.depth + 2 && parent == Some("On") {
                dev.snapshot.on = parse_bool(&val);
            } else if dev.plugin_param_depth.is_some() && parent == Some("ParameterValue") {
                if let Some(pname) = dev.plugin_param_name.as_ref()
                    && !pname.is_empty()
                {
                    dev.snapshot.params.insert(pname.clone(), val);
                }
            } else if dev.rack_hasher.is_none()
                && let Some(param_key) = device_param_key(stack, dev.depth)
            {
                dev.snapshot.params.insert(param_key, val);
            }
        }
    }

    // Clips (both arrangement and session slots).
    if open_clip.is_none()
        && matches!(name, "AudioClip" | "MidiClip")
        && let Some(id) = attr(e, "Id")
    {
        let kind = if name == "AudioClip" {
            ClipKind::Audio
        } else {
            ClipKind::Midi
        };
        *open_clip = Some(OpenClip {
            depth,
            snapshot: ClipSnapshot {
                kind,
                id,
                name: String::new(),
                sample_name: None,
                start: None,
                end: None,
                disabled: None,
                content_hash: 0,
                midi: MidiSummary::default(),
            },
            hasher: Hasher::default(),
            in_notes: None,
            in_source_context: None,
            current_key: None,
            pending_key_onsets: Vec::new(),
            onset_counts: HashMap::new(),
        });
    } else if let Some(clip) = open_clip.as_mut() {
        let rel = depth.saturating_sub(clip.depth);
        if rel == 1 {
            match name {
                "Name" => {
                    if let Some(val) = attr(e, "Value") {
                        clip.snapshot.name = val;
                    }
                }
                "CurrentStart" => {
                    clip.snapshot.start = attr(e, "Value").and_then(|v| v.parse::<f64>().ok());
                }
                "CurrentEnd" => {
                    clip.snapshot.end = attr(e, "Value").and_then(|v| v.parse::<f64>().ok());
                }
                "Disabled" => {
                    clip.snapshot.disabled = attr(e, "Value").as_deref().and_then(parse_bool);
                }
                "Notes" => clip.in_notes = Some(depth),
                "PitchCoarse" | "PitchFine" | "SampleVolume" | "IsWarped" | "WarpMode" => {
                    if let Some(val) = attr(e, "Value") {
                        clip.hasher.kv(name, &val);
                    }
                }
                _ => {}
            }
        } else if clip.in_notes.is_some()
            && matches!(name, "KeyTrack" | "MidiKey" | "MidiNoteEvent")
        {
            clip.hasher.tag(name);
            if name == "KeyTrack" {
                clip.current_key = None;
                clip.pending_key_onsets.clear();
            } else if name == "MidiKey" {
                clip.current_key = attr(e, "Value").and_then(|v| v.parse::<u8>().ok());
            } else if name == "MidiNoteEvent" && attr(e, "IsEnabled").as_deref() != Some("false") {
                let bucket = attr(e, "Time")
                    .and_then(|v| v.parse::<f64>().ok())
                    .map(|t| (t * 16.0).round() as i64)
                    .unwrap_or(0);
                clip.pending_key_onsets.push(bucket);
            }
            for item in e.attributes().flatten() {
                let key = item.key.as_ref();
                if matches!(key, "Id" | "NoteId") {
                    continue;
                }
                if let Ok(val) = item.normalized_value(XmlVersion::default()) {
                    clip.hasher.kv(key, &val);
                }
            }
        } else if clip.snapshot.kind == ClipKind::Audio
            && name == "SourceContext"
            && clip.in_source_context.is_none()
        {
            clip.in_source_context = Some(depth);
        } else if clip.snapshot.kind == ClipKind::Audio
            && (name == "WarpMarker"
                || (clip.in_source_context.is_none() && matches!(name, "RelativePath" | "Path")))
        {
            if matches!(name, "RelativePath" | "Path")
                && clip.snapshot.sample_name.is_none()
                && let Some(val) = attr(e, "Value")
            {
                clip.snapshot.sample_name = file_name_only(&val);
            }
            clip.hasher.tag(name);
            for item in e.attributes().flatten() {
                let key = item.key.as_ref();
                if key == "Id" {
                    continue;
                }
                if let Ok(val) = item.normalized_value(XmlVersion::default()) {
                    clip.hasher.kv(key, &val);
                }
            }
        }
    }
}

#[allow(clippy::too_many_arguments)]
fn handle_close(
    name: &str,
    depth: usize,
    out: &mut PartSnapshot,
    mixer_depth: &mut Option<usize>,
    send_holder: &mut Option<(usize, String)>,
    devices_depth: &mut Option<usize>,
    open_device: &mut Option<OpenDevice>,
    open_clip: &mut Option<OpenClip>,
    automation_depth: &mut Option<usize>,
    open_envelope: &mut Option<OpenEnvelope>,
) {
    if open_envelope.as_ref().is_some_and(|env| env.depth == depth) {
        let env = open_envelope.take().unwrap();
        if let Some(pointee) = env.pointee_id {
            out.envelopes.insert(pointee, env.hasher.finish());
        }
    }
    if *automation_depth == Some(depth) {
        *automation_depth = None;
    }
    if send_holder.as_ref().is_some_and(|(d, _)| *d == depth) {
        *send_holder = None;
    }
    if *mixer_depth == Some(depth) {
        *mixer_depth = None;
    }
    if let Some(dev) = open_device.as_mut() {
        if matches!(name, "ProcessorState" | "ControllerState" | "Buffer") {
            dev.in_blob = false;
        }
        if dev.in_plugin_info == Some(depth) {
            dev.in_plugin_info = None;
        }
        if dev.plugin_param_depth == Some(depth) {
            dev.plugin_param_depth = None;
            dev.plugin_param_name = None;
        }
        if dev.depth == depth {
            let mut dev = open_device.take().unwrap();
            if dev.snapshot.name.is_empty() {
                dev.snapshot.name = device_element_name(&dev.snapshot.tag);
            }
            if let Some(hasher) = dev.rack_hasher {
                dev.snapshot.rack_hash = Some(hasher.finish());
            }
            out.devices.push(dev.snapshot);
        }
    }
    if *devices_depth == Some(depth) {
        *devices_depth = None;
    }
    if let Some(clip) = open_clip.as_mut() {
        if clip.in_notes.is_some() && name == "KeyTrack" {
            if !clip.pending_key_onsets.is_empty() {
                clip.snapshot.midi.note_count += clip.pending_key_onsets.len();
                if let Some(key) = clip.current_key {
                    clip.snapshot.midi.min_key =
                        Some(clip.snapshot.midi.min_key.map_or(key, |m| m.min(key)));
                    clip.snapshot.midi.max_key =
                        Some(clip.snapshot.midi.max_key.map_or(key, |m| m.max(key)));
                }
                for bucket in clip.pending_key_onsets.drain(..) {
                    let count = clip.onset_counts.entry(bucket).or_default();
                    *count += 1;
                    clip.snapshot.midi.max_polyphony = clip.snapshot.midi.max_polyphony.max(*count);
                }
            }
            clip.current_key = None;
        }
        if clip.in_notes == Some(depth) {
            clip.in_notes = None;
        }
        if clip.in_source_context == Some(depth) {
            clip.in_source_context = None;
        }
        if clip.depth == depth {
            let mut clip = open_clip.take().unwrap();
            clip.snapshot.content_hash = clip.hasher.finish();
            out.clips.push(clip.snapshot);
        }
    }
}

fn automation_target_label(
    stack: &[String],
    mixer_depth: Option<usize>,
    send_holder: Option<&(usize, String)>,
    open_device: Option<&OpenDevice>,
) -> Option<String> {
    let parent = stack
        .len()
        .checked_sub(2)
        .and_then(|idx| stack.get(idx))
        .map(String::as_str)?;
    if let Some(dev) = open_device {
        let dev_name = if dev.snapshot.name.is_empty() {
            device_element_name(&dev.snapshot.tag)
        } else {
            dev.snapshot.name.clone()
        };
        if let Some(pname) = dev.plugin_param_name.as_deref()
            && !pname.is_empty()
        {
            return Some(format!("{dev_name} {pname}"));
        }
        if parent == "On" {
            return Some(format!("{dev_name} On"));
        }
        if let Some(key) = device_param_key(stack, dev.depth) {
            return Some(format!("{dev_name} {}", clean_param_name(&key)));
        }
        return Some(dev_name);
    }
    if mixer_depth.is_some() {
        if let Some((_, send_id)) = send_holder
            && parent == "Send"
        {
            return Some(format!("Send:{send_id}"));
        }
        if matches!(parent, "Volume" | "Pan" | "Speaker" | "Tempo") {
            return Some(if parent == "Speaker" {
                "Mute".to_string()
            } else {
                parent.to_string()
            });
        }
    }
    None
}

/// Relative path from the device element to the parameter owning `<Manual>` or `<AutomationTarget>`,
/// e.g. `Threshold` or `Bands.0/Freq`.
fn device_param_key(stack: &[String], device_depth: usize) -> Option<String> {
    let slice = stack.get(device_depth..stack.len().saturating_sub(1))?;
    if slice.is_empty() || slice.len() > 3 {
        return None;
    }
    let leaf = slice.last()?.as_str();
    if IGNORED_PARAMS.contains(&leaf) {
        return None;
    }
    Some(slice.join("/"))
}
