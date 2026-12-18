//! Structured, LLM-friendly `DetailedDiff` representation and plain-text prompt formatting.

use super::clauses::signed;
use super::{Scalar, ScalarChange};
use crate::meta::TrackKind;

/// Structured, LLM-friendly summary of everything that changed between two saves, combining metadata structure
/// (track hierarchy, groups, devices, scalars, clips, samples) with per-part DAW internals.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct DetailedDiff {
    pub scalars: Vec<ScalarChange>,
    pub tracks_added: Vec<TrackDetail>,
    pub tracks_removed: Vec<TrackDetail>,
    pub tracks_changed: Vec<TrackChange>,
    pub sections_changed: Vec<SectionChange>,
    pub clip_deltas: Option<(i64, i64)>,
    pub samples_added: Vec<String>,
    pub samples_removed: Vec<String>,
    pub samples_replaced: Vec<String>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TrackDetail {
    pub name: String,
    pub kind: Option<TrackKind>,
    pub group: Option<String>,
    pub devices: Vec<String>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TrackChange {
    pub name: String,
    pub renamed_from: Option<String>,
    pub kind: Option<TrackKind>,
    pub group: Option<String>,
    /// Existing devices on the track (for instrument/role context when no device was added or removed).
    pub existing_devices: Vec<String>,
    pub devices_added: Vec<String>,
    pub devices_removed: Vec<String>,
    pub details: Vec<String>,
    /// Plugins whose only observed change was an opaque state blob diff (no bypass or named parameter change).
    pub blob_only_plugins: Vec<String>,
}

impl TrackChange {
    /// True when this track has no confirmed XML/metadata changes and only opaque plugin blob diffs.
    pub fn is_blob_only(&self) -> bool {
        self.renamed_from.is_none()
            && self.devices_added.is_empty()
            && self.devices_removed.is_empty()
            && self.details.is_empty()
            && !self.blob_only_plugins.is_empty()
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SectionChange {
    pub tag: String,
    pub details: Vec<String>,
    /// Plugins on this section whose only observed change was an opaque state blob diff.
    pub blob_only_plugins: Vec<String>,
}

impl SectionChange {
    pub fn is_blob_only(&self) -> bool {
        self.details.is_empty() && !self.blob_only_plugins.is_empty()
    }
}

const MAX_PROMPT_TRACKS_ADDED: usize = 12;
const MAX_PROMPT_TRACKS_CHANGED: usize = 24;
const MAX_PROMPT_DETAILS_PER_TRACK: usize = 6;
const MAX_PROMPT_SAMPLES: usize = 10;

fn kind_label(kind: Option<TrackKind>) -> &'static str {
    match kind {
        Some(TrackKind::Audio) => "audio",
        Some(TrackKind::Midi) => "midi",
        Some(TrackKind::Return) => "return",
        Some(TrackKind::Group) => "group",
        Some(TrackKind::Master) => "master",
        Some(TrackKind::Other) | None => "track",
    }
}

impl DetailedDiff {
    pub fn is_empty(&self) -> bool {
        self.scalars.is_empty()
            && self.tracks_added.is_empty()
            && self.tracks_removed.is_empty()
            && self.tracks_changed.is_empty()
            && self.sections_changed.is_empty()
            && self.clip_deltas.is_none_or(|(a, m)| a == 0 && m == 0)
            && self.samples_added.is_empty()
            && self.samples_removed.is_empty()
            && self.samples_replaced.is_empty()
    }

    /// Compact, plain-text description of the diff tailored for small and fast LLMs.
    pub fn to_prompt_text(&self, set_name: Option<&str>) -> String {
        let mut lines = Vec::new();
        if let Some(name) = set_name.filter(|s| !s.trim().is_empty()) {
            lines.push(format!("Set: {name}"));
        }
        for change in &self.scalars {
            if let Some(to) = change.to.as_deref()
                && let Some(scalar) = Scalar::named_for(&change.field, "DAW")
                    .or_else(|| (!change.field.is_empty()).then_some(Scalar::DawVersion))
                && let Some(clause) = scalar.clause(change.from.as_deref(), to)
            {
                lines.push(clause.text);
            }
        }
        if !self.tracks_added.is_empty() {
            lines.push("Tracks added:".to_string());
            for track in self.tracks_added.iter().take(MAX_PROMPT_TRACKS_ADDED) {
                let mut line = format!("- [{}] {}", kind_label(track.kind), track.name);
                if let Some(group) = &track.group {
                    line.push_str(&format!(" (in group: {group})"));
                }
                if !track.devices.is_empty() {
                    line.push_str(&format!(" [{}]", track.devices.join(", ")));
                }
                lines.push(line);
            }
            if self.tracks_added.len() > MAX_PROMPT_TRACKS_ADDED {
                lines.push(format!(
                    "- ... and {} more tracks added",
                    self.tracks_added.len() - MAX_PROMPT_TRACKS_ADDED
                ));
            }
        }
        if !self.tracks_removed.is_empty() {
            lines.push("Tracks removed:".to_string());
            for track in self.tracks_removed.iter().take(MAX_PROMPT_TRACKS_ADDED) {
                let mut line = format!("- [{}] {}", kind_label(track.kind), track.name);
                if let Some(group) = &track.group {
                    line.push_str(&format!(" (in group: {group})"));
                }
                lines.push(line);
            }
            if self.tracks_removed.len() > MAX_PROMPT_TRACKS_ADDED {
                lines.push(format!(
                    "- ... and {} more tracks removed",
                    self.tracks_removed.len() - MAX_PROMPT_TRACKS_ADDED
                ));
            }
        }
        let concrete_tracks: Vec<&TrackChange> = self
            .tracks_changed
            .iter()
            .filter(|track| !track.is_blob_only())
            .collect();
        let concrete_sections: Vec<&SectionChange> = self
            .sections_changed
            .iter()
            .filter(|section| !section.is_blob_only())
            .collect();
        let has_concrete = !self.scalars.is_empty()
            || !self.tracks_added.is_empty()
            || !self.tracks_removed.is_empty()
            || !concrete_tracks.is_empty()
            || !concrete_sections.is_empty()
            || self.clip_deltas.is_some_and(|(a, m)| a != 0 || m != 0)
            || !self.samples_added.is_empty()
            || !self.samples_removed.is_empty()
            || !self.samples_replaced.is_empty();

        if !concrete_tracks.is_empty() {
            lines.push("Tracks changed:".to_string());
            for track in concrete_tracks.iter().take(MAX_PROMPT_TRACKS_CHANGED) {
                let mut line = format!("- [{}] {}", kind_label(track.kind), track.name);
                if let Some(old) = &track.renamed_from {
                    line.push_str(&format!(" (renamed from {old})"));
                }
                if let Some(group) = &track.group {
                    line.push_str(&format!(" (in group: {group})"));
                }
                if !track.existing_devices.is_empty()
                    && track.devices_added.is_empty()
                    && track.devices_removed.is_empty()
                {
                    let shown: Vec<&str> = track
                        .existing_devices
                        .iter()
                        .take(4)
                        .map(String::as_str)
                        .collect();
                    line.push_str(&format!(" [chain: {}]", shown.join(", ")));
                }
                let mut notes: Vec<String> = Vec::new();
                for dev in &track.devices_added {
                    notes.push(format!("+{dev}"));
                }
                for dev in &track.devices_removed {
                    notes.push(format!("\u{2212}{dev}"));
                }
                for detail in track.details.iter().take(MAX_PROMPT_DETAILS_PER_TRACK) {
                    notes.push(detail.clone());
                }
                if notes.is_empty() {
                    notes.push("edited".to_string());
                }
                line.push_str(": ");
                line.push_str(&notes.join("; "));
                lines.push(line);
            }
            if concrete_tracks.len() > MAX_PROMPT_TRACKS_CHANGED {
                lines.push(format!(
                    "- ... and {} more tracks changed",
                    concrete_tracks.len() - MAX_PROMPT_TRACKS_CHANGED
                ));
            }
        }
        for section in &concrete_sections {
            if section.details.is_empty() {
                lines.push(format!("Section changed: {}", section.tag));
            } else {
                lines.push(format!(
                    "Section {} changed: {}",
                    section.tag,
                    section
                        .details
                        .iter()
                        .take(MAX_PROMPT_DETAILS_PER_TRACK)
                        .cloned()
                        .collect::<Vec<_>>()
                        .join("; ")
                ));
            }
        }
        if !has_concrete {
            let blob_tracks: Vec<&TrackChange> = self
                .tracks_changed
                .iter()
                .filter(|track| track.is_blob_only())
                .collect();
            let blob_sections: Vec<&SectionChange> = self
                .sections_changed
                .iter()
                .filter(|section| section.is_blob_only())
                .collect();
            if !blob_tracks.is_empty() || !blob_sections.is_empty() {
                lines.push(
                    "Plugin state blobs changed (no mixer, clip, automation, or named parameter changes; may include untouched plugins with runtime state):"
                        .to_string(),
                );
                for track in blob_tracks.iter().take(MAX_PROMPT_TRACKS_CHANGED) {
                    let mut line = format!("- [{}] {}", kind_label(track.kind), track.name);
                    if let Some(group) = &track.group {
                        line.push_str(&format!(" (in group: {group})"));
                    }
                    line.push_str(": ");
                    line.push_str(&track.blob_only_plugins.join(", "));
                    lines.push(line);
                }
                if blob_tracks.len() > MAX_PROMPT_TRACKS_CHANGED {
                    lines.push(format!(
                        "- ... and {} more tracks with plugin blob changes",
                        blob_tracks.len() - MAX_PROMPT_TRACKS_CHANGED
                    ));
                }
                for section in blob_sections {
                    lines.push(format!(
                        "- [section] {}: {}",
                        section.tag,
                        section.blob_only_plugins.join(", ")
                    ));
                }
            }
        }
        if let Some((audio, midi)) = self.clip_deltas {
            let mut parts = Vec::new();
            if audio != 0 {
                parts.push(signed(audio, "audio clip"));
            }
            if midi != 0 {
                parts.push(signed(midi, "midi clip"));
            }
            if !parts.is_empty() {
                lines.push(format!("Clip counts: {}", parts.join(", ")));
            }
        }
        if !self.samples_added.is_empty() {
            let shown: Vec<&str> = self
                .samples_added
                .iter()
                .take(MAX_PROMPT_SAMPLES)
                .map(String::as_str)
                .collect();
            let extra = self.samples_added.len().saturating_sub(MAX_PROMPT_SAMPLES);
            let suffix = if extra > 0 {
                format!(" (+{extra} more)")
            } else {
                String::new()
            };
            lines.push(format!("Samples added: {}{suffix}", shown.join(", ")));
        }
        if !self.samples_removed.is_empty() {
            let shown: Vec<&str> = self
                .samples_removed
                .iter()
                .take(MAX_PROMPT_SAMPLES)
                .map(String::as_str)
                .collect();
            let extra = self
                .samples_removed
                .len()
                .saturating_sub(MAX_PROMPT_SAMPLES);
            let suffix = if extra > 0 {
                format!(" (+{extra} more)")
            } else {
                String::new()
            };
            lines.push(format!("Samples removed: {}{suffix}", shown.join(", ")));
        }
        if !self.samples_replaced.is_empty() {
            lines.push(format!(
                "Samples replaced: {}",
                self.samples_replaced.join(", ")
            ));
        }
        lines.join("\n")
    }
}
