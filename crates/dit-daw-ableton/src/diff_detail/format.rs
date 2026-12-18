//! Human-readable formatting of structured `DeepPartDiff` values into compact `PartDiff` lines.

use dit_core::{
    DeepAutomationDiff, DeepChangeStatus, DeepClipDiff, DeepClipKind, DeepMidiSummary,
    DeepPartDiff, DeepSendDiff, DeepValueChange, PartDiff, PartDiffContext,
};

use super::compare::{UNRESOLVED_PARAM_PREFIX, diff_part};

/// The most named parameter changes shown per device before falling back to a count.
const MAX_NAMED_PARAMS: usize = 3;

/// The most named automation targets shown per track before falling back to a count.
const MAX_AUTOMATION_TARGETS: usize = 3;

const NOTE_NAMES: [&str; 12] = [
    "C", "C#", "D", "D#", "E", "F", "F#", "G", "G#", "A", "A#", "B",
];

pub(super) fn round_1(value: f64) -> f64 {
    let r = (value * 10.0).round() / 10.0;
    if r == 0.0 { 0.0 } else { r }
}

pub(super) fn round_2(value: f64) -> f64 {
    let r = (value * 100.0).round() / 100.0;
    if r == 0.0 { 0.0 } else { r }
}

pub(super) fn round_3(value: f64) -> f64 {
    let r = (value * 1000.0).round() / 1000.0;
    if r == 0.0 { 0.0 } else { r }
}

/// Converts a linear Ableton mixer gain (`0.0..=2.0`, unity = `1.0`) to dB, returning `None` for `-inf dB`.
pub(super) fn linear_to_db(linear: f64) -> Option<f64> {
    if !linear.is_finite() || linear <= 0.00032 {
        None
    } else {
        Some(round_1(20.0 * linear.log10()))
    }
}

/// Formats an optional dB value (`None` = `-inf dB`) as a compact display string.
fn format_db_opt(db: Option<f64>) -> String {
    match db {
        None => "-inf dB".to_string(),
        Some(db) if db.abs() < 0.05 => "0.0 dB".to_string(),
        Some(db) => format!("{db:+.1} dB"),
    }
}

/// Formats an Ableton pan value (`-1.0..=1.0`) in Live's `50L..C..50R` scale.
pub(super) fn format_pan(pan: f64) -> String {
    if !pan.is_finite() {
        return "\u{2014}".to_string();
    }
    let clamped = pan.clamp(-1.0, 1.0);
    let pct = (clamped * 50.0).round() as i32;
    if pct == 0 {
        "C".to_string()
    } else if pct < 0 {
        format!("{}L", -pct)
    } else {
        format!("{pct}R")
    }
}

/// Formats a compact parameter value (stripping noisy float precision).
pub(super) fn format_param_value(raw: &str) -> String {
    if let Ok(n) = raw.parse::<f64>()
        && n.is_finite()
    {
        if (n - n.round()).abs() < 1e-4 {
            return format!("{}", n.round() as i64);
        }
        let rounded = format!("{n:.2}");
        return rounded
            .trim_end_matches('0')
            .trim_end_matches('.')
            .to_string();
    }
    raw.to_string()
}

/// Ableton Live MIDI note name (C3 = MIDI 60, C-2 = MIDI 0, G8 = MIDI 127).
pub(super) fn midi_note_name(key: u8) -> String {
    let note = NOTE_NAMES[(key % 12) as usize];
    let octave = (key as i32 / 12) - 2;
    format!("{note}{octave}")
}

/// Cleans an Ableton XML parameter path (`Bands.0/Freq`, `DryWet`) into a concise readable label.
pub(super) fn clean_param_name(raw: &str) -> String {
    let mut parts: Vec<String> = Vec::new();
    for segment in raw.split('/') {
        if let Some((prefix, idx)) = segment.split_once('.')
            && let Ok(n) = idx.parse::<usize>()
        {
            let singular = prefix.strip_suffix('s').unwrap_or(prefix);
            parts.push(format!("{singular} {}", n + 1));
        } else if segment != "ParameterA" && segment != "ParameterB" {
            parts.push(segment.to_string());
        }
    }
    parts.join(" ")
}

pub(super) fn send_label(send_id: &str, return_names: &[String]) -> Option<String> {
    let idx = send_id.parse::<usize>().ok()?;
    return_names.get(idx).cloned()
}

pub(super) fn locator_for_beat(beat: Option<f64>, locators: &[(f64, String)]) -> Option<&str> {
    let beat = beat?;
    locators
        .iter()
        .rev()
        .find(|(time, _)| *time <= beat + 1e-3)
        .map(|(_, name)| name.as_str())
}

pub(super) fn bar_range(
    start: Option<f64>,
    end: Option<f64>,
    beats_per_bar: f64,
) -> Option<[f64; 2]> {
    let (s, e) = (start?, end?);
    if !s.is_finite() || !e.is_finite() || s < 0.0 || e <= s {
        return None;
    }
    let bpb = if beats_per_bar.is_finite() && beats_per_bar > 0.0 {
        beats_per_bar
    } else {
        4.0
    };
    Some([round_2(s / bpb + 1.0), round_2(e / bpb + 1.0)])
}

pub(crate) fn describe(
    tag: Option<&str>,
    before: &[u8],
    after: &[u8],
    context: &PartDiffContext,
) -> PartDiff {
    let structured = diff_part(tag, before, after, context);
    format_part_diff(tag, &structured, context)
}

/// Renders compact LLM prompt lines directly from a structured [`DeepPartDiff`], separating
/// confirmed XML/parameter edits from opaque blob-only plugin changes.
fn format_part_diff(tag: Option<&str>, part: &DeepPartDiff, context: &PartDiffContext) -> PartDiff {
    let mut out = Vec::new();
    let mut blob_only_plugins = Vec::new();

    // Mute / freeze / routing.
    if let Some(mixer) = &part.mixer {
        match &mixer.muted {
            Some(DeepValueChange {
                from: Some(false),
                to: Some(true),
            }) => out.push("muted".to_string()),
            Some(DeepValueChange {
                from: Some(true),
                to: Some(false),
            }) => out.push("unmuted".to_string()),
            _ => {}
        }
    }
    match &part.frozen {
        Some(DeepValueChange {
            from: Some(false),
            to: Some(true),
        }) => out.push("froze track".to_string()),
        Some(DeepValueChange {
            from: Some(true),
            to: Some(false),
        }) => out.push("unfroze track".to_string()),
        _ => {}
    }
    if part.routing.is_some() {
        out.push("changed routing".to_string());
    }

    // Mixer volume / pan / named sends.
    if let Some(mixer) = &part.mixer {
        if let Some(vol) = &mixer.volume_db {
            out.push(format!(
                "volume {} -> {}",
                format_db_opt(vol.from),
                format_db_opt(vol.to)
            ));
        }
        if let Some(DeepValueChange {
            from: Some(pa),
            to: Some(pb),
        }) = &mixer.pan_display
        {
            out.push(format!("pan {pa} -> {pb}"));
        } else if let Some(DeepValueChange {
            from: Some(pa),
            to: Some(pb),
        }) = &mixer.pan
        {
            out.push(format!("pan {} -> {}", format_pan(*pa), format_pan(*pb)));
        }
        format_sends(&mixer.sends, &context.return_names, &mut out);
    }

    // Devices: master tracks emit adds/removes here (regular tracks report them from SetMeta);
    // all tracks emit bypass and parameter/blob/rack tweaks.
    let is_master = matches!(tag, Some("MainTrack" | "MasterTrack"));
    if is_master {
        for dev in &part.devices {
            if dev.status == DeepChangeStatus::Added {
                out.push(format!("+{}", dev.name));
            }
        }
        for dev in &part.devices {
            if dev.status == DeepChangeStatus::Removed {
                out.push(format!("\u{2212}{}", dev.name));
            }
        }
    }
    for dev in &part.devices {
        if dev.status != DeepChangeStatus::Changed {
            continue;
        }
        match &dev.bypassed {
            Some(DeepValueChange {
                from: Some(false),
                to: Some(true),
            }) => out.push(format!("bypassed {}", dev.name)),
            Some(DeepValueChange {
                from: Some(true),
                to: Some(false),
            }) => out.push(format!("enabled {}", dev.name)),
            _ => {}
        }
        let total_params = dev.params.len() + dev.more_params_count.unwrap_or(0);
        if total_params > 0 {
            if total_params <= MAX_NAMED_PARAMS {
                let formatted: Vec<String> = dev
                    .params
                    .iter()
                    .map(|p| match (&p.from, &p.to) {
                        (Some(f), Some(t)) => format!("{}: {f} -> {t}", p.name),
                        _ => p.name.clone(),
                    })
                    .collect();
                out.push(format!("tweaked {} ({})", dev.name, formatted.join(", ")));
            } else {
                out.push(format!("tweaked {} ({total_params} params)", dev.name));
            }
        } else if dev.rack_changed {
            out.push(format!("tweaked {}", dev.name));
        } else if dev.blob_changed && dev.bypassed.is_none() {
            blob_only_plugins.push(dev.name.clone());
        }
    }

    // Clips.
    format_clips(&part.clips, &mut out);

    // Automation.
    format_automation(&part.automation, &mut out);

    out.extend(part.details.iter().cloned());
    PartDiff {
        details: out,
        blob_only_plugins,
    }
}

fn format_sends(sends: &[DeepSendDiff], return_names: &[String], out: &mut Vec<String>) {
    let mut named_changes = Vec::new();
    let mut unnamed = false;
    for send in sends {
        if return_names.iter().any(|name| name == &send.target) {
            let from = send.from_db.unwrap_or(-70.0);
            let to = send.to_db.unwrap_or(-70.0);
            let dir = if to > from { "increased" } else { "lowered" };
            named_changes.push(format!("{dir} send to {}", send.target));
        } else {
            unnamed = true;
        }
    }
    if !named_changes.is_empty() {
        for change in named_changes.into_iter().take(2) {
            out.push(change);
        }
    } else if unnamed {
        out.push("adjusted sends".to_string());
    }
}

fn format_automation(automation: &[DeepAutomationDiff], out: &mut Vec<String>) {
    if automation.is_empty() {
        return;
    }
    let labels: Vec<&str> = automation
        .iter()
        .map(|a| a.target.as_str())
        .filter(|target| !target.starts_with(UNRESOLVED_PARAM_PREFIX))
        .collect();
    if labels.is_empty() {
        out.push("edited automation".to_string());
    } else if labels.len() <= MAX_AUTOMATION_TARGETS {
        out.push(format!("automated {}", labels.join(", ")));
    } else {
        out.push(format!("automated {} params", labels.len()));
    }
}

fn describe_midi_shape(
    is_edit: bool,
    summary: &DeepMidiSummary,
    section: Option<&str>,
) -> Option<String> {
    let mut notes = Vec::new();
    if is_edit {
        let delta = summary.note_count_after as i64 - summary.note_count_before as i64;
        if delta > 0 {
            notes.push(format!("+{delta} notes"));
        } else if delta < 0 {
            notes.push(format!("\u{2212}{} notes", -delta));
        }
    } else if summary.note_count_after > 0 {
        notes.push(format!("{} notes", summary.note_count_after));
    }
    if summary.note_count_after > 0 {
        if summary.max_polyphony >= 3 {
            notes.push("polyphonic chords".to_string());
        } else if summary.max_polyphony == 1 && summary.max_key.is_some_and(|k| k <= 52) {
            notes.push("monophonic bassline".to_string());
        } else if summary.max_polyphony == 1 {
            notes.push("monophonic line".to_string());
        }
        let min_name = summary
            .min_key_name
            .clone()
            .or_else(|| summary.min_key.map(midi_note_name));
        let max_name = summary
            .max_key_name
            .clone()
            .or_else(|| summary.max_key.map(midi_note_name));
        if let (Some(lo), Some(hi)) = (min_name, max_name) {
            if lo == hi {
                notes.push(lo);
            } else {
                notes.push(format!("{lo}-{hi}"));
            }
        }
    }
    if let Some(sec) = section {
        notes.push(format!("in {sec}"));
    }
    (!notes.is_empty()).then(|| notes.join(", "))
}

fn format_clips(clips: &[DeepClipDiff], out: &mut Vec<String>) {
    let mut added_audio: Vec<&DeepClipDiff> = Vec::new();
    let mut added_midi: Vec<&DeepClipDiff> = Vec::new();
    let (mut removed_audio, mut removed_midi) = (0usize, 0usize);
    let mut edited_midi: Vec<&DeepClipDiff> = Vec::new();
    let mut edited_audio: Vec<&DeepClipDiff> = Vec::new();
    let mut rearranged_sections: Vec<&str> = Vec::new();
    let mut rearranged = false;

    for clip in clips {
        match clip.status {
            DeepChangeStatus::Added => match clip.kind {
                DeepClipKind::Audio => added_audio.push(clip),
                DeepClipKind::Midi => added_midi.push(clip),
            },
            DeepChangeStatus::Removed => match clip.kind {
                DeepClipKind::Audio => removed_audio += 1,
                DeepClipKind::Midi => removed_midi += 1,
            },
            DeepChangeStatus::Changed => {
                if clip.content_changed {
                    match clip.kind {
                        DeepClipKind::Midi => edited_midi.push(clip),
                        DeepClipKind::Audio => edited_audio.push(clip),
                    }
                }
                if !clip.content_changed || clip.disabled.is_some() {
                    rearranged = true;
                    if let Some(sec) = clip.locator.as_deref()
                        && !rearranged_sections.contains(&sec)
                    {
                        rearranged_sections.push(sec);
                    }
                }
            }
        }
    }

    if !added_audio.is_empty() {
        if added_audio.len() == 1 {
            let clip = added_audio[0];
            let label = clip
                .sample_name
                .as_deref()
                .or((!clip.name.is_empty()).then_some(clip.name.as_str()));
            let sec = clip.locator.as_deref();
            match (label, sec) {
                (Some(l), Some(s)) => out.push(format!("added audio clip \"{l}\" (in {s})")),
                (Some(l), None) => out.push(format!("added audio clip \"{l}\"")),
                (None, Some(s)) => out.push(format!("added 1 audio clip (in {s})")),
                (None, None) => out.push("added 1 audio clip".to_string()),
            }
        } else {
            out.push(clip_count("added", added_audio.len(), "audio clip"));
        }
    }
    if !added_midi.is_empty() {
        if added_midi.len() == 1 {
            let clip = added_midi[0];
            let shape = clip
                .midi_summary
                .as_ref()
                .and_then(|s| describe_midi_shape(false, s, clip.locator.as_deref()));
            let named = (!clip.name.is_empty()).then_some(clip.name.as_str());
            match (named, shape) {
                (Some(n), Some(sh)) => out.push(format!("added MIDI clip \"{n}\" ({sh})")),
                (Some(n), None) => out.push(format!("added MIDI clip \"{n}\"")),
                (None, Some(sh)) => out.push(format!("added 1 MIDI clip ({sh})")),
                (None, None) => out.push("added 1 MIDI clip".to_string()),
            }
        } else {
            out.push(clip_count("added", added_midi.len(), "MIDI clip"));
        }
    }
    if removed_audio > 0 {
        out.push(clip_count("removed", removed_audio, "audio clip"));
    }
    if removed_midi > 0 {
        out.push(clip_count("removed", removed_midi, "MIDI clip"));
    }
    if !edited_midi.is_empty() {
        if edited_midi.len() == 1 {
            let clip = edited_midi[0];
            let shape = clip
                .midi_summary
                .as_ref()
                .and_then(|s| describe_midi_shape(true, s, clip.locator.as_deref()));
            let named = (!clip.name.is_empty()).then_some(clip.name.as_str());
            match (named, shape) {
                (Some(n), Some(sh)) => out.push(format!("edited MIDI notes in \"{n}\" ({sh})")),
                (Some(n), None) => out.push(format!("edited MIDI notes in \"{n}\"")),
                (None, Some(sh)) => out.push(format!("edited MIDI notes ({sh})")),
                (None, None) => out.push("edited MIDI notes".to_string()),
            }
        } else {
            let min_key = edited_midi
                .iter()
                .filter_map(|c| c.midi_summary.as_ref()?.min_key)
                .min();
            let max_key = edited_midi
                .iter()
                .filter_map(|c| c.midi_summary.as_ref()?.max_key)
                .max();
            let combined = DeepMidiSummary {
                note_count_before: edited_midi
                    .iter()
                    .filter_map(|c| c.midi_summary.as_ref())
                    .map(|s| s.note_count_before)
                    .sum(),
                note_count_after: edited_midi
                    .iter()
                    .filter_map(|c| c.midi_summary.as_ref())
                    .map(|s| s.note_count_after)
                    .sum(),
                min_key,
                max_key,
                min_key_name: min_key.map(midi_note_name),
                max_key_name: max_key.map(midi_note_name),
                max_polyphony: edited_midi
                    .iter()
                    .filter_map(|c| c.midi_summary.as_ref())
                    .map(|s| s.max_polyphony)
                    .max()
                    .unwrap_or(0),
            };
            match describe_midi_shape(true, &combined, None) {
                Some(sh) => out.push(format!("edited MIDI notes ({sh})")),
                None => out.push("edited MIDI notes".to_string()),
            }
        }
    }
    if !edited_audio.is_empty() {
        if edited_audio.len() == 1 {
            let clip = edited_audio[0];
            let label = clip
                .sample_name
                .as_deref()
                .or((!clip.name.is_empty()).then_some(clip.name.as_str()));
            match label {
                Some(l) => out.push(format!("edited audio clip \"{l}\"")),
                None => out.push("edited audio clip".to_string()),
            }
        } else {
            out.push("edited audio clips".to_string());
        }
    }
    if rearranged {
        if rearranged_sections.len() == 1 {
            out.push(format!("rearranged clips (in {})", rearranged_sections[0]));
        } else {
            out.push("rearranged clips".to_string());
        }
    }
}

fn clip_count(verb: &str, count: usize, noun: &str) -> String {
    let plural = if count == 1 { "" } else { "s" };
    format!("{verb} {count} {noun}{plural}")
}
