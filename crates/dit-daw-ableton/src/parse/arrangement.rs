//! The set's timeline: the clips of each track's main arrangement lane, and
//! whether the tempo is automated.
//!
//! Session slots, take lanes and frozen renders hold clips too, under other
//! paths, so only the two paths Live writes the arrangement lane at count.

use std::collections::{HashMap, HashSet};

use dit_core::{Arrangement, ArrangementClip, ArrangementLocator, ArrangementTrack, SetMeta};

use super::palette::track_color;
use super::structure::MAX_TRACKS;
use super::{Path, Tag, Visitor};

/// A clip in a track's main arrangement lane: audio under `Sample`, MIDI
/// under `ClipTimeable`.
const CLIP: [&str; 10] = [
    "*",
    "LiveSet",
    "Tracks",
    "*",
    "DeviceChain",
    "MainSequencer",
    "Sample|ClipTimeable",
    "ArrangerAutomation",
    "Events",
    "AudioClip|MidiClip",
];

const TRACK: [&str; 4] = ["*", "LiveSet", "Tracks", "*"];

const USER_NAME: [&str; 6] = ["*", "LiveSet", "Tracks", "*", "Name", "UserName"];

const TEMPO_TARGET: [&str; 7] = [
    "*",
    "LiveSet",
    "MainTrack|MasterTrack",
    "DeviceChain",
    "Mixer",
    "Tempo",
    "AutomationTarget",
];

/// An automation envelope of the master track.
const ENVELOPE: [&str; 6] = [
    "*",
    "LiveSet",
    "MainTrack|MasterTrack",
    "AutomationEnvelopes",
    "Envelopes",
    "AutomationEnvelope",
];

#[derive(Default)]
pub(super) struct Timeline {
    live_major: Option<u32>,
    /// Each track's clips and user-given name, by track id.
    tracks: HashMap<i64, (String, Vec<ArrangementClip>)>,
    track_count: usize,
    track: Option<i64>,
    clip: Option<Clip>,
    length_beats: f64,
    tempo_target: Option<String>,
    envelope: Envelope,
    /// The pointee ids of the master envelopes whose value is not constant.
    moving: HashSet<String>,
}

#[derive(Default)]
struct Clip {
    start: Option<f64>,
    end: Option<f64>,
    name: Option<String>,
    color: Option<String>,
    muted: bool,
}

#[derive(Default)]
struct Envelope {
    pointee: Option<String>,
    first: Option<f64>,
    moves: bool,
}

impl Visitor for Timeline {
    fn start(&mut self, path: &Path, tag: &Tag) {
        let depth = path.depth();
        if depth == 1 {
            self.live_major = als::schema::parse_live_major(
                tag.attr("Creator").as_deref(),
                tag.attr("MinorVersion").as_deref(),
            );
        } else if path.is(&TRACK) {
            self.track_count += 1;
            self.track = tag.attr_i64("Id");
            if let Some(id) = self.track {
                self.tracks.entry(id).or_default();
            }
        } else if path.is(&USER_NAME) {
            if let Some(track) = self.track.and_then(|id| self.tracks.get_mut(&id)) {
                track.0 = tag.value().unwrap_or_default();
            }
        } else if path.is(&CLIP) && tag.attr("Id").is_some() {
            self.clip = Some(Clip {
                start: tag.attr_f64("Time"),
                ..Clip::default()
            });
        } else if depth == CLIP.len() + 1 && path.starts_with(&CLIP) {
            self.clip_field(path.current().unwrap_or_default(), tag);
        } else if path.is(&TEMPO_TARGET) {
            self.tempo_target = tag.attr("Id");
        } else if path.is(&ENVELOPE) {
            self.envelope = Envelope::default();
        } else if path.starts_with(&ENVELOPE) {
            match path.current() {
                Some("PointeeId") => self.envelope.pointee = tag.value(),
                Some("FloatEvent") => {
                    if let Some(value) = tag.value_f64() {
                        let first = *self.envelope.first.get_or_insert(value);
                        self.envelope.moves |= value != first;
                    }
                }
                _ => {}
            }
        }
    }

    fn end(&mut self, path: &Path) {
        if path.is(&CLIP) {
            self.close_clip();
        } else if path.is(&TRACK) {
            self.track = None;
        } else if path.is(&ENVELOPE)
            && self.envelope.moves
            && let Some(pointee) = self.envelope.pointee.take()
        {
            self.moving.insert(pointee);
        }
    }
}

impl Timeline {
    fn clip_field(&mut self, element: &str, tag: &Tag) {
        let Some(clip) = self.clip.as_mut() else {
            return;
        };
        match element {
            "CurrentStart" => clip.start = tag.value_f64().or(clip.start),
            "CurrentEnd" => clip.end = tag.value_f64(),
            "Name" => clip.name = tag.value().filter(|name| !name.is_empty()),
            "Disabled" => clip.muted = tag.value_bool() == Some(true),
            "Color" | "ColorIndex" => {
                clip.color = tag
                    .value_i64()
                    .and_then(|value| track_color(element, value, self.live_major))
                    .map(str::to_string);
            }
            _ => {}
        }
    }

    fn close_clip(&mut self) {
        let Some(Clip {
            start: Some(start),
            end: Some(end),
            name,
            color,
            muted,
        }) = self.clip.take()
        else {
            return;
        };
        self.length_beats = self.length_beats.max(end);
        if let Some(track) = self.track.and_then(|id| self.tracks.get_mut(&id)) {
            track.1.push(ArrangementClip {
                start,
                end,
                name,
                color,
                muted,
            });
        }
    }

    /// The arrangement of a set whose scalar fields and structure are `meta`.
    pub(super) fn finish(mut self, meta: SetMeta, locators: Vec<(f64, String)>) -> Arrangement {
        let tracks = meta
            .structure
            .map(|structure| structure.tracks)
            .unwrap_or_default()
            .into_iter()
            .map(|track| {
                let (user_name, mut clips) = track
                    .id
                    .and_then(|id| self.tracks.remove(&id))
                    .unwrap_or_default();
                clips.sort_by(|a, b| a.start.total_cmp(&b.start));
                ArrangementTrack {
                    id: track.id,
                    name: if track.name.is_empty() {
                        user_name
                    } else {
                        track.name
                    },
                    kind: track.kind,
                    color: track.color,
                    group_id: track.group_id,
                    clips,
                }
            })
            .collect();
        Arrangement {
            length_beats: self.length_beats,
            beats_per_bar: beats_per_bar(meta.time_signature.as_deref()),
            time_signature: meta.time_signature,
            tempo: meta.tempo,
            tempo_changes: self
                .tempo_target
                .is_some_and(|target| self.moving.contains(&target)),
            locators: locators
                .into_iter()
                .map(|(beat, name)| ArrangementLocator { beat, name })
                .collect(),
            tracks,
            truncated: self.track_count > MAX_TRACKS,
        }
    }
}

/// Quarter-note beats in one bar of `"<num>/<den>"`, else 4.
fn beats_per_bar(time_signature: Option<&str>) -> f64 {
    time_signature
        .and_then(|signature| signature.split_once('/'))
        .and_then(|(num, den)| Some((num.parse::<u32>().ok()?, den.parse::<u32>().ok()?)))
        .filter(|&(num, den)| num > 0 && den > 0)
        .map_or(4.0, |(num, den)| f64::from(num) * 4.0 / f64::from(den))
}

#[cfg(test)]
mod tests {
    use dit_core::{Arrangement, TrackKind};

    use crate::parse::arrangement;

    fn read(doc: &str) -> Arrangement {
        arrangement(doc.as_bytes()).unwrap()
    }

    fn clip(tag: &str, start: f64, end: f64, more: &str) -> String {
        format!(
            r#"<{tag} Id="0" Time="{start}"><CurrentStart Value="{start}" /><CurrentEnd Value="{end}" />{more}</{tag}>"#
        )
    }

    fn slot(clip: &str) -> String {
        format!(
            r#"<ClipSlotList><ClipSlot Id="0"><ClipSlot><Value>{clip}</Value></ClipSlot></ClipSlot></ClipSlotList>"#
        )
    }

    fn events(lane: &str, clips: &str) -> String {
        format!(
            "<{lane}><ArrangerAutomation><Events>{clips}</Events></ArrangerAutomation></{lane}>"
        )
    }

    fn set(tracks: &str, tempo_events: &str) -> String {
        format!(
            r#"<Ableton Creator="Ableton Live 12.1"><LiveSet>
<Tracks>{tracks}</Tracks>
<MainTrack>
  <AutomationEnvelopes><Envelopes>
    <AutomationEnvelope Id="0"><EnvelopeTarget><PointeeId Value="8" /></EnvelopeTarget>
      <Automation><Events>{tempo_events}</Events></Automation></AutomationEnvelope>
  </Envelopes></AutomationEnvelopes>
  <DeviceChain><Mixer>
    <Tempo><Manual Value="120" /><AutomationTarget Id="8" /></Tempo>
    <TimeSignature><Manual Value="302" /></TimeSignature>
  </Mixer></DeviceChain>
</MainTrack>
<Locators><Locators>
  <Locator Id="1"><Time Value="12" /><Name Value="Drop" /></Locator>
  <Locator Id="0"><Time Value="0" /><Name Value="Intro" /></Locator>
</Locators></Locators>
</LiveSet></Ableton>"#
        )
    }

    #[test]
    fn maps_only_the_arrangement_lane_of_each_track() {
        let midi = events(
            "ClipTimeable",
            &(clip("MidiClip", 16.0, 24.0, r#"<Disabled Value="true" />"#)
                + &clip(
                    "MidiClip",
                    0.0,
                    8.0,
                    r#"<Name Value="Riff" /><Color Value="0" />"#,
                )),
        );
        let audio = events("Sample", &clip("AudioClip", 4.0, 12.0, ""));
        // Session, frozen and take-lane clips all end later than the real ones.
        let session = slot(&clip("AudioClip", 0.0, 400.0, ""));
        let frozen = events("Sample", &clip("AudioClip", 0.0, 500.0, ""));
        let take = clip("AudioClip", 0.0, 600.0, "");
        let tracks = format!(
            r#"<GroupTrack Id="10"><Name><EffectiveName Value="Drums" /></Name></GroupTrack>
<AudioTrack Id="11"><Name><EffectiveName Value="Kick" /></Name><Color Value="14" /><TrackGroupId Value="10" />
  <TakeLanes><TakeLanes><TakeLane Id="0"><ClipAutomation><Events>{take}</Events></ClipAutomation></TakeLane></TakeLanes></TakeLanes>
  <DeviceChain><MainSequencer>{session}{audio}</MainSequencer><FreezeSequencer>{frozen}</FreezeSequencer></DeviceChain>
</AudioTrack>
<MidiTrack Id="12"><Name><EffectiveName Value="" /><UserName Value="Lead" /></Name>
  <DeviceChain><MainSequencer>{midi}</MainSequencer></DeviceChain>
</MidiTrack>"#
        );
        let map = read(&set(
            &tracks,
            r#"<FloatEvent Id="0" Time="-63072000" Value="120" /><FloatEvent Id="1" Time="8" Value="140" />"#,
        ));

        assert_eq!(map.length_beats, 24.0);
        assert_eq!(map.beats_per_bar, 3.0);
        assert_eq!(map.time_signature.as_deref(), Some("6/8"));
        assert_eq!(map.tempo.as_deref(), Some("120"));
        assert!(map.tempo_changes);
        let locators: Vec<_> = map
            .locators
            .iter()
            .map(|l| (l.beat, l.name.as_str()))
            .collect();
        assert_eq!(locators, [(0.0, "Intro"), (12.0, "Drop")]);

        let [group, kick, lead] = &map.tracks[..] else {
            panic!("three tracks, got {:?}", map.tracks);
        };
        assert_eq!((group.kind, group.clips.len()), (TrackKind::Group, 0));
        assert_eq!((kick.id, kick.group_id), (Some(11), Some(10)));
        assert!(kick.color.is_some());
        assert_eq!(
            kick.clips
                .iter()
                .map(|c| (c.start, c.end))
                .collect::<Vec<_>>(),
            [(4.0, 12.0)]
        );
        assert_eq!(lead.name, "Lead");
        let [riff, muted] = &lead.clips[..] else {
            panic!("two clips, got {:?}", lead.clips);
        };
        assert_eq!(
            (riff.name.as_deref(), riff.color.as_deref(), riff.muted),
            (Some("Riff"), Some("#ff94a6"), false)
        );
        assert_eq!((muted.start, muted.muted), (16.0, true));
    }

    #[test]
    fn a_session_only_set_at_a_steady_tempo_has_no_length() {
        let tracks = format!(
            r#"<MidiTrack Id="1"><DeviceChain><MainSequencer>{}</MainSequencer></DeviceChain></MidiTrack>"#,
            slot(&clip("MidiClip", 0.0, 16.0, ""))
        );
        let map = read(&set(
            &tracks,
            r#"<FloatEvent Id="0" Time="-63072000" Value="120" />"#,
        ));

        assert_eq!(map.length_beats, 0.0);
        assert!(map.tracks[0].clips.is_empty());
        assert!(!map.tempo_changes);
    }
}
