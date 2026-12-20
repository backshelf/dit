//! Standalone read-only dry-run coverage report for a parsed [`AlsSet`].
//!
//! Owns [`CoverageReport`] and [`summarize`], giving CLI/tools an immediate structured audit of
//! tracks, clips, MIDI notes, take lanes, sends, sidechains, automation envelopes, devices, racks,
//! plugins, and unique sample references without writing any output project.

use std::collections::{BTreeMap, BTreeSet};
use std::fmt;

use crate::ir::{AlsDevice, AlsRackKind, AlsSet, AlsTrack, AlsTrackKind, AlsWarpMode};

/// Read-only summary of everything parsed from an Ableton Live Set.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
#[cfg_attr(feature = "serde", derive(serde::Serialize, serde::Deserialize))]
pub struct CoverageReport {
    /// `<Ableton Creator="...">` string.
    pub creator: String,
    /// Number of `<AudioTrack>` tracks.
    pub audio_tracks: usize,
    /// Number of `<MidiTrack>` tracks.
    pub midi_tracks: usize,
    /// Number of `<GroupTrack>` tracks.
    pub group_tracks: usize,
    /// Number of `<ReturnTrack>` tracks.
    pub return_tracks: usize,
    /// Total arrangement audio clips across all tracks.
    pub arrangement_audio_clips: usize,
    /// Arrangement audio clips with `loop_on == true`.
    pub looped_audio_clips: usize,
    /// Arrangement audio clips by warp mode label.
    pub warp_mode_counts: BTreeMap<String, usize>,
    /// Arrangement audio clips referencing a groove (`groove_id.is_some()`).
    pub grooved_audio_clips: usize,
    /// Arrangement MIDI clips referencing a groove (`groove_id.is_some()`).
    pub grooved_midi_clips: usize,
    /// Total arrangement MIDI clips across all tracks.
    pub arrangement_midi_clips: usize,
    /// Total MIDI notes across all arrangement MIDI clips.
    pub total_midi_notes: usize,
    /// Disabled (muted) MIDI notes (`is_enabled == false`).
    pub muted_midi_notes: usize,
    /// Total comping take lanes across all tracks.
    pub take_lanes: usize,
    /// Total freeze audio clips (`FreezeSequencer`).
    pub freeze_clips: usize,
    /// Total dropped Session View clips.
    pub dropped_session_clips: usize,
    /// Total active track sends (`level > -70 dB`).
    pub active_sends: usize,
    /// Total active external sidechains (`enabled && target != AudioIn/None`).
    pub active_sidechains: usize,
    /// Total track + master automation envelopes.
    pub total_automation_envelopes: usize,
    /// Track + master automation envelopes with `> 1` event.
    pub active_automation_envelopes: usize,
    /// Track + master envelopes whose `pointee_id` did not resolve in `pointee_table`.
    pub unresolved_automation_envelopes: usize,
    /// Total audio clip envelopes.
    pub audio_clip_envelopes: usize,
    /// Total MIDI clip envelopes.
    pub midi_clip_envelopes: usize,
    /// Total recursive device instances (including inside racks).
    pub total_devices: usize,
    /// Device count histogram by XML tag name.
    pub device_histogram: BTreeMap<String, usize>,
    /// Count of Audio Effect Racks.
    pub audio_effect_racks: usize,
    /// Count of Instrument Racks.
    pub instrument_racks: usize,
    /// Count of MIDI Effect Racks.
    pub midi_effect_racks: usize,
    /// Count of Drum Racks.
    pub drum_racks: usize,
    /// Total return chains across all racks.
    pub rack_return_chains: usize,
    /// Total VST3 plugin instances.
    pub vst3_plugins: usize,
    /// Total AU plugin instances.
    pub au_plugins: usize,
    /// Total VST2 plugin instances.
    pub vst2_plugins: usize,
    /// Total Max for Live / unknown device instances.
    pub unknown_devices: usize,
    /// Total sample refs embedded in `OriginalSimpler` devices.
    pub simpler_sample_refs: usize,
    /// Total unique `(path, relative_path)` sample references across clips and devices.
    pub unique_sample_refs: usize,
}

/// Computes a [`CoverageReport`] for a parsed [`AlsSet`].
pub fn summarize(set: &AlsSet) -> CoverageReport {
    let mut r = CoverageReport {
        creator: set.creator.clone(),
        dropped_session_clips: set.dropped_session_clips.len(),
        ..CoverageReport::default()
    };
    let mut unique_refs: BTreeSet<(String, String)> = BTreeSet::new();

    for track in &set.tracks {
        match track.kind {
            AlsTrackKind::Audio => r.audio_tracks += 1,
            AlsTrackKind::Midi => r.midi_tracks += 1,
            AlsTrackKind::Group => r.group_tracks += 1,
            AlsTrackKind::Return => r.return_tracks += 1,
            AlsTrackKind::Master => {}
        }
        visit_track(track, set, &mut r, &mut unique_refs);
    }
    visit_track(&set.master_track, set, &mut r, &mut unique_refs);

    r.unique_sample_refs = unique_refs.len();
    r
}

fn visit_track(
    track: &AlsTrack,
    set: &AlsSet,
    r: &mut CoverageReport,
    unique_refs: &mut BTreeSet<(String, String)>,
) {
    r.take_lanes += track.take_lanes.len();
    r.freeze_clips += track.freeze_clips.len();

    for send in &track.sends {
        if send.level > 0.000_32 {
            r.active_sends += 1;
        }
    }

    for clip in &track.audio_clips {
        r.arrangement_audio_clips += 1;
        if clip.loop_region.loop_on {
            r.looped_audio_clips += 1;
        }
        if clip.groove_id.is_some() {
            r.grooved_audio_clips += 1;
        }
        let label = warp_mode_label(clip.warp_mode);
        *r.warp_mode_counts.entry(label).or_insert(0) += 1;
        r.audio_clip_envelopes += clip.clip_envelopes.len();
        if let Some(fr) = &clip.file_ref {
            record_file_ref(fr, unique_refs);
        }
    }

    for clip in &track.midi_clips {
        r.arrangement_midi_clips += 1;
        if clip.groove_id.is_some() {
            r.grooved_midi_clips += 1;
        }
        r.total_midi_notes += clip.notes.len();
        r.muted_midi_notes += clip.notes.iter().filter(|n| !n.is_enabled).count();
        r.midi_clip_envelopes += clip.clip_envelopes.len();
    }

    for lane in &track.take_lanes {
        for clip in &lane.audio_clips {
            if let Some(fr) = &clip.file_ref {
                record_file_ref(fr, unique_refs);
            }
        }
    }

    for clip in &track.freeze_clips {
        if let Some(fr) = &clip.file_ref {
            record_file_ref(fr, unique_refs);
        }
    }

    for env in &track.automation_envelopes {
        r.total_automation_envelopes += 1;
        if env.is_active() {
            r.active_automation_envelopes += 1;
        }
        if !set.pointee_table.contains_key(&env.pointee_id) {
            r.unresolved_automation_envelopes += 1;
        }
    }

    for dev in &track.device_chain {
        visit_device(dev, r, unique_refs);
    }
}

fn visit_device(
    dev: &AlsDevice,
    r: &mut CoverageReport,
    unique_refs: &mut BTreeSet<(String, String)>,
) {
    r.total_devices += 1;
    *r.device_histogram
        .entry(dev.xml_tag().to_string())
        .or_insert(0) += 1;

    match dev {
        AlsDevice::Rack {
            kind,
            chains,
            return_chains,
            ..
        } => {
            match kind {
                AlsRackKind::AudioEffect => r.audio_effect_racks += 1,
                AlsRackKind::Instrument => r.instrument_racks += 1,
                AlsRackKind::MidiEffect => r.midi_effect_racks += 1,
                AlsRackKind::Drum => r.drum_racks += 1,
            }
            r.rack_return_chains += return_chains.len();
            for chain in chains.iter().chain(return_chains.iter()) {
                for child in &chain.devices {
                    visit_device(child, r, unique_refs);
                }
            }
        }
        AlsDevice::Vst3Plugin { sidechain, .. } => {
            r.vst3_plugins += 1;
            if sidechain
                .as_ref()
                .is_some_and(crate::ir::AlsSidechain::is_active_external)
            {
                r.active_sidechains += 1;
            }
        }
        AlsDevice::AuPlugin { sidechain, .. } => {
            r.au_plugins += 1;
            if sidechain
                .as_ref()
                .is_some_and(crate::ir::AlsSidechain::is_active_external)
            {
                r.active_sidechains += 1;
            }
        }
        AlsDevice::Vst2Plugin { sidechain, .. } => {
            r.vst2_plugins += 1;
            if sidechain
                .as_ref()
                .is_some_and(crate::ir::AlsSidechain::is_active_external)
            {
                r.active_sidechains += 1;
            }
        }
        AlsDevice::Native {
            tag,
            sidechain,
            sample_refs,
            ..
        } => {
            if sidechain
                .as_ref()
                .is_some_and(crate::ir::AlsSidechain::is_active_external)
            {
                r.active_sidechains += 1;
            }
            if tag == "OriginalSimpler" {
                r.simpler_sample_refs += sample_refs.len();
            }
            for fr in sample_refs {
                record_file_ref(fr, unique_refs);
            }
        }
        AlsDevice::Unknown { sample_refs, .. } => {
            r.unknown_devices += 1;
            for fr in sample_refs {
                record_file_ref(fr, unique_refs);
            }
        }
    }
}

fn record_file_ref(fr: &crate::ir::AlsFileRef, unique_refs: &mut BTreeSet<(String, String)>) {
    let p = fr.path.clone().unwrap_or_default();
    let rp = fr.relative_path.clone().unwrap_or_default();
    if !p.is_empty() || !rp.is_empty() {
        unique_refs.insert((p, rp));
    }
}

fn warp_mode_label(mode: AlsWarpMode) -> String {
    match mode {
        AlsWarpMode::Beats => "Beats".to_string(),
        AlsWarpMode::Tones => "Tones".to_string(),
        AlsWarpMode::Texture => "Texture".to_string(),
        AlsWarpMode::RePitch => "Re-Pitch".to_string(),
        AlsWarpMode::Complex => "Complex".to_string(),
        AlsWarpMode::ComplexPro => "Complex Pro".to_string(),
        AlsWarpMode::Unknown(code) => format!("Unknown({code})"),
    }
}

impl CoverageReport {
    /// Formats this coverage summary as a human-readable Markdown report.
    pub fn to_markdown(&self) -> String {
        let mut out = String::new();
        out.push_str("# Ableton Live Set Dry-Run Coverage Report\n\n");
        if !self.creator.is_empty() {
            out.push_str(&format!("- **Creator**: `{}`\n", self.creator));
        }
        let mixable = self.audio_tracks + self.midi_tracks + self.group_tracks + self.return_tracks;
        out.push_str(&format!(
            "- **Tracks**: {mixable} (+ Master) — {} audio, {} MIDI, {} group, {} return\n",
            self.audio_tracks, self.midi_tracks, self.group_tracks, self.return_tracks
        ));
        out.push_str(&format!(
            "- **Audio Clips**: {} ({} looped, {} take lanes, {} freeze clips)\n",
            self.arrangement_audio_clips,
            self.looped_audio_clips,
            self.take_lanes,
            self.freeze_clips
        ));
        out.push_str(&format!(
            "- **MIDI Clips**: {} ({} notes, {} muted)\n",
            self.arrangement_midi_clips, self.total_midi_notes, self.muted_midi_notes
        ));
        out.push_str(&format!(
            "- **Automation**: {} active / {} total ({} unresolved), {} audio + {} MIDI clip envelopes\n",
            self.active_automation_envelopes,
            self.total_automation_envelopes,
            self.unresolved_automation_envelopes,
            self.audio_clip_envelopes,
            self.midi_clip_envelopes
        ));
        out.push_str(&format!(
            "- **Devices**: {} total — {} VST3, {} AU, {} VST2, {} racks ({} drum, {} return chains), {} M4L/unknown\n",
            self.total_devices,
            self.vst3_plugins,
            self.au_plugins,
            self.vst2_plugins,
            self.audio_effect_racks
                + self.instrument_racks
                + self.midi_effect_racks
                + self.drum_racks,
            self.drum_racks,
            self.rack_return_chains,
            self.unknown_devices
        ));
        out.push_str(&format!(
            "- **Routing & Media**: {} active sends, {} active sidechains, {} unique sample refs, {} dropped session clips\n",
            self.active_sends,
            self.active_sidechains,
            self.unique_sample_refs,
            self.dropped_session_clips
        ));
        out
    }
}

impl fmt::Display for CoverageReport {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.to_markdown())
    }
}
