//! Snapshot comparison producing structured `DeepPartDiff` values.

use std::collections::{BTreeMap, BTreeSet, HashMap};

use dit_core::{
    DeepAutomationDiff, DeepChangeStatus, DeepClipDiff, DeepClipKind, DeepDeviceDiff,
    DeepDeviceParamDiff, DeepMidiSummary, DeepMixerDiff, DeepPartDiff, DeepRoutingDiff,
    DeepSendDiff, DeepValueChange, MAX_DEEP_PARAMS_PER_DEVICE, PartDiffContext,
};

use super::format::{
    bar_range, clean_param_name, format_pan, format_param_value, linear_to_db, locator_for_beat,
    midi_note_name, round_3, send_label,
};
use super::snapshot::{
    ClipKind, ClipSnapshot, DeviceSnapshot, MidiSummary, PartSnapshot, parse_part,
};

fn deep_clip_kind(kind: ClipKind) -> DeepClipKind {
    match kind {
        ClipKind::Audio => DeepClipKind::Audio,
        ClipKind::Midi => DeepClipKind::Midi,
    }
}

pub(crate) fn diff_part(
    _tag: Option<&str>,
    before: &[u8],
    after: &[u8],
    context: &PartDiffContext,
) -> DeepPartDiff {
    let a = parse_part(before);
    let b = parse_part(after);
    let beats_per_bar = context.beats_per_bar.unwrap_or(4.0);

    // Mixer: mute (inverted Ableton Speaker), volume dB, pan, sends.
    let muted = match (a.mixer.speaker, b.mixer.speaker) {
        (Some(sa), Some(sb)) if sa != sb => Some(DeepValueChange {
            from: Some(!sa),
            to: Some(!sb),
        }),
        _ => None,
    };
    let volume_db = if let (Some(va), Some(vb)) = (a.mixer.volume, b.mixer.volume) {
        let db_a = if va <= 0.00032 {
            -70.0
        } else {
            20.0 * va.log10()
        };
        let db_b = if vb <= 0.00032 {
            -70.0
        } else {
            20.0 * vb.log10()
        };
        ((db_a - db_b).abs() >= 0.2).then(|| DeepValueChange {
            from: linear_to_db(va),
            to: linear_to_db(vb),
        })
    } else {
        None
    };
    let (pan, pan_display) = if let (Some(pa), Some(pb)) = (a.mixer.pan, b.mixer.pan)
        && (pa - pb).abs() >= 0.02
    {
        (
            Some(DeepValueChange {
                from: Some(round_3(pa)),
                to: Some(round_3(pb)),
            }),
            Some(DeepValueChange {
                from: Some(format_pan(pa)),
                to: Some(format_pan(pb)),
            }),
        )
    } else {
        (None, None)
    };
    let sends = diff_sends(&a.mixer.sends, &b.mixer.sends, &context.return_names);
    let mixer_raw = DeepMixerDiff {
        volume_db,
        pan,
        pan_display,
        muted,
        sends,
    };
    let mixer = (!mixer_raw.is_empty()).then_some(mixer_raw);

    // Freeze and routing.
    let frozen = match (a.frozen, b.frozen) {
        (Some(fa), Some(fb)) if fa != fb => Some(DeepValueChange {
            from: Some(fa),
            to: Some(fb),
        }),
        _ => None,
    };
    let routing_raw = DeepRoutingDiff {
        input: (a.routing_in != b.routing_in).then(|| DeepValueChange {
            from: a.routing_in.clone(),
            to: b.routing_in.clone(),
        }),
        output: (a.routing_out != b.routing_out).then(|| DeepValueChange {
            from: a.routing_out.clone(),
            to: b.routing_out.clone(),
        }),
    };
    let routing = (!routing_raw.is_empty()).then_some(routing_raw);

    let devices = diff_devices(&a.devices, &b.devices);
    let clips = diff_clips(&a.clips, &b.clips, &context.locators, beats_per_bar);
    let automation = diff_automation(&a, &b, &context.return_names);

    DeepPartDiff {
        mixer,
        routing,
        frozen,
        devices,
        clips,
        automation,
        details: Vec::new(),
    }
}

fn diff_sends(
    before: &BTreeMap<String, f64>,
    after: &BTreeMap<String, f64>,
    return_names: &[String],
) -> Vec<DeepSendDiff> {
    let mut keys: Vec<&str> = before
        .keys()
        .chain(after.keys())
        .map(String::as_str)
        .collect::<BTreeSet<_>>()
        .into_iter()
        .collect();
    keys.sort_by(|a, b| match (a.parse::<usize>(), b.parse::<usize>()) {
        (Ok(na), Ok(nb)) => na.cmp(&nb),
        _ => a.cmp(b),
    });

    let mut sends = Vec::new();
    for id in keys {
        let va = before.get(id).copied().unwrap_or(0.0);
        let vb = after.get(id).copied().unwrap_or(0.0);
        if (va - vb).abs() < 0.01 {
            continue;
        }
        let target = send_label(id, return_names).unwrap_or_else(|| format!("Send {id}"));
        sends.push(DeepSendDiff {
            target,
            from_db: linear_to_db(va),
            to_db: linear_to_db(vb),
        });
    }
    sends
}

fn keyed_devices(devices: &[DeviceSnapshot]) -> Vec<((&str, &str, usize), &DeviceSnapshot)> {
    let mut seen: HashMap<(&str, &str), usize> = HashMap::new();
    devices
        .iter()
        .map(|dev| {
            let count = seen.entry((dev.tag.as_str(), dev.id.as_str())).or_default();
            let key = (dev.tag.as_str(), dev.id.as_str(), *count);
            *count += 1;
            (key, dev)
        })
        .collect()
}

fn diff_devices(before: &[DeviceSnapshot], after: &[DeviceSnapshot]) -> Vec<DeepDeviceDiff> {
    let a_keyed = keyed_devices(before);
    let b_keyed = keyed_devices(after);
    let a_map: HashMap<(&str, &str, usize), &DeviceSnapshot> = a_keyed.iter().copied().collect();
    let b_map: HashMap<(&str, &str, usize), &DeviceSnapshot> = b_keyed.iter().copied().collect();

    let mut out = Vec::new();
    for (key, dev) in &b_keyed {
        match a_map.get(key) {
            None => out.push(DeepDeviceDiff {
                name: dev.name.clone(),
                tag: dev.tag.clone(),
                status: DeepChangeStatus::Added,
                is_plugin: dev.is_plugin,
                bypassed: None,
                params: Vec::new(),
                more_params_count: None,
                blob_changed: false,
                rack_changed: false,
            }),
            Some(earlier) => {
                let bypassed = match (earlier.on, dev.on) {
                    (Some(a_on), Some(b_on)) if a_on != b_on => Some(DeepValueChange {
                        from: Some(!a_on),
                        to: Some(!b_on),
                    }),
                    _ => None,
                };
                let mut changed_params: Vec<DeepDeviceParamDiff> = Vec::new();
                for (k, v) in &dev.params {
                    let prev = earlier.params.get(k);
                    if prev != Some(v) {
                        changed_params.push(DeepDeviceParamDiff {
                            name: clean_param_name(k),
                            from: prev.map(|p| format_param_value(p)),
                            to: Some(format_param_value(v)),
                        });
                    }
                }
                for (k, prev) in &earlier.params {
                    if !dev.params.contains_key(k) {
                        changed_params.push(DeepDeviceParamDiff {
                            name: clean_param_name(k),
                            from: Some(format_param_value(prev)),
                            to: None,
                        });
                    }
                }
                let more_params_count = if changed_params.len() > MAX_DEEP_PARAMS_PER_DEVICE {
                    let extra = changed_params.len() - MAX_DEEP_PARAMS_PER_DEVICE;
                    changed_params.truncate(MAX_DEEP_PARAMS_PER_DEVICE);
                    Some(extra)
                } else {
                    None
                };
                let blob_changed = earlier.blobs != dev.blobs;
                let rack_changed = earlier.rack_hash != dev.rack_hash;
                if bypassed.is_some() || !changed_params.is_empty() || blob_changed || rack_changed
                {
                    out.push(DeepDeviceDiff {
                        name: dev.name.clone(),
                        tag: dev.tag.clone(),
                        status: DeepChangeStatus::Changed,
                        is_plugin: dev.is_plugin,
                        bypassed,
                        params: changed_params,
                        more_params_count,
                        blob_changed,
                        rack_changed,
                    });
                }
            }
        }
    }
    for (key, dev) in &a_keyed {
        if !b_map.contains_key(key) {
            out.push(DeepDeviceDiff {
                name: dev.name.clone(),
                tag: dev.tag.clone(),
                status: DeepChangeStatus::Removed,
                is_plugin: dev.is_plugin,
                bypassed: None,
                params: Vec::new(),
                more_params_count: None,
                blob_changed: false,
                rack_changed: false,
            });
        }
    }
    out
}

fn keyed_clips(clips: &[ClipSnapshot]) -> Vec<((ClipKind, &str, usize), &ClipSnapshot)> {
    let mut seen: HashMap<(ClipKind, &str), usize> = HashMap::new();
    clips
        .iter()
        .map(|clip| {
            let count = seen.entry((clip.kind, clip.id.as_str())).or_default();
            let key = (clip.kind, clip.id.as_str(), *count);
            *count += 1;
            (key, clip)
        })
        .collect()
}

fn build_midi_summary(
    note_count_before: usize,
    note_count_after: usize,
    midi: &MidiSummary,
) -> DeepMidiSummary {
    DeepMidiSummary {
        note_count_before,
        note_count_after,
        min_key: midi.min_key,
        max_key: midi.max_key,
        min_key_name: midi.min_key.map(midi_note_name),
        max_key_name: midi.max_key.map(midi_note_name),
        max_polyphony: midi.max_polyphony,
    }
}

fn diff_clips(
    before: &[ClipSnapshot],
    after: &[ClipSnapshot],
    locators: &[(f64, String)],
    beats_per_bar: f64,
) -> Vec<DeepClipDiff> {
    let a_keyed = keyed_clips(before);
    let b_keyed = keyed_clips(after);
    let a_map: HashMap<(ClipKind, &str, usize), &ClipSnapshot> = a_keyed.iter().copied().collect();
    let b_map: HashMap<(ClipKind, &str, usize), &ClipSnapshot> = b_keyed.iter().copied().collect();

    let mut out = Vec::new();
    for (key, clip) in &b_keyed {
        match a_map.get(key) {
            None => out.push(DeepClipDiff {
                kind: deep_clip_kind(clip.kind),
                name: clip.name.clone(),
                status: DeepChangeStatus::Added,
                sample_name: clip.sample_name.clone(),
                bar_range: bar_range(clip.start, clip.end, beats_per_bar),
                locator: locator_for_beat(clip.start, locators).map(str::to_owned),
                disabled: None,
                content_changed: false,
                midi_summary: (clip.kind == ClipKind::Midi)
                    .then(|| build_midi_summary(0, clip.midi.note_count, &clip.midi)),
            }),
            Some(earlier) => {
                let content_changed = earlier.content_hash != clip.content_hash;
                let range_changed = earlier.start != clip.start || earlier.end != clip.end;
                let disabled = (earlier.disabled != clip.disabled).then_some(DeepValueChange {
                    from: earlier.disabled,
                    to: clip.disabled,
                });
                if content_changed || range_changed || disabled.is_some() {
                    out.push(DeepClipDiff {
                        kind: deep_clip_kind(clip.kind),
                        name: clip.name.clone(),
                        status: DeepChangeStatus::Changed,
                        sample_name: clip.sample_name.clone(),
                        bar_range: bar_range(clip.start, clip.end, beats_per_bar),
                        locator: locator_for_beat(clip.start, locators).map(str::to_owned),
                        disabled,
                        content_changed,
                        midi_summary: (clip.kind == ClipKind::Midi).then(|| {
                            build_midi_summary(
                                earlier.midi.note_count,
                                clip.midi.note_count,
                                &clip.midi,
                            )
                        }),
                    });
                }
            }
        }
    }
    for (key, clip) in &a_keyed {
        if !b_map.contains_key(key) {
            out.push(DeepClipDiff {
                kind: deep_clip_kind(clip.kind),
                name: clip.name.clone(),
                status: DeepChangeStatus::Removed,
                sample_name: clip.sample_name.clone(),
                bar_range: bar_range(clip.start, clip.end, beats_per_bar),
                locator: locator_for_beat(clip.start, locators).map(str::to_owned),
                disabled: None,
                content_changed: false,
                midi_summary: (clip.kind == ClipKind::Midi)
                    .then(|| build_midi_summary(clip.midi.note_count, 0, &clip.midi)),
            });
        }
    }
    out
}

pub(super) const UNRESOLVED_PARAM_PREFIX: &str = "Parameter #";

fn diff_automation(
    before: &PartSnapshot,
    after: &PartSnapshot,
    return_names: &[String],
) -> Vec<DeepAutomationDiff> {
    let mut changed: Vec<(&str, DeepChangeStatus)> = Vec::new();
    for (id, hash) in &after.envelopes {
        match before.envelopes.get(id) {
            None => changed.push((id.as_str(), DeepChangeStatus::Added)),
            Some(prev) if prev != hash => changed.push((id.as_str(), DeepChangeStatus::Changed)),
            Some(_) => {}
        }
    }
    for id in before.envelopes.keys() {
        if !after.envelopes.contains_key(id) {
            changed.push((id.as_str(), DeepChangeStatus::Removed));
        }
    }

    let mut out: Vec<DeepAutomationDiff> = Vec::new();
    for (id, status) in changed {
        let raw = after
            .automation_targets
            .get(id)
            .or_else(|| before.automation_targets.get(id));
        let target = match raw {
            Some(raw) => {
                if let Some(send_id) = raw.strip_prefix("Send:") {
                    send_label(send_id, return_names).map_or_else(
                        || format!("Send {send_id}"),
                        |name| format!("send to {name}"),
                    )
                } else {
                    raw.clone()
                }
            }
            None => format!("{UNRESOLVED_PARAM_PREFIX}{id}"),
        };
        if !out.iter().any(|item| item.target == target) {
            out.push(DeepAutomationDiff { target, status });
        }
    }
    out
}
