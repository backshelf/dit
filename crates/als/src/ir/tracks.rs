//! Track, mixer, routing, send, and take-lane IR types.
//!
//! Owns [`AlsTrack`] and its direct mixer/routing sub-structures.

use crate::ir::automation::AlsAutomationEnvelope;
use crate::ir::clips::{AlsAudioClip, AlsMidiClip};
use crate::ir::devices::AlsDevice;

/// Kind of track in an Ableton Live Set.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
#[cfg_attr(feature = "serde", derive(serde::Serialize, serde::Deserialize))]
pub enum AlsTrackKind {
    /// `<AudioTrack>`
    Audio,
    /// `<MidiTrack>`
    Midi,
    /// `<GroupTrack>`
    Group,
    /// `<ReturnTrack>`
    Return,
    /// `<MasterTrack>` (Live 10–11) or `<MainTrack>` (Live 12–13)
    Master,
}

/// Track stereo panning mode (`<PanMode>`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
#[cfg_attr(feature = "serde", derive(serde::Serialize, serde::Deserialize))]
pub enum AlsPanMode {
    /// Standard stereo balance pan (`PanMode == 0`).
    #[default]
    StereoBalance,
    /// Split left/right stereo pan (`PanMode == 1`).
    SplitStereo,
}

/// Track input monitoring switch (`<MonitoringEnum>`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
#[cfg_attr(feature = "serde", derive(serde::Serialize, serde::Deserialize))]
pub enum AlsMonitoringMode {
    /// Always monitor input (`0`).
    In,
    /// Automatic monitoring (`1`, Ableton default).
    #[default]
    Auto,
    /// Input monitoring disabled (`2`).
    Off,
}

/// Track delay offset (`<TrackDelay>`), either in milliseconds or samples.
#[derive(Debug, Clone, Copy, PartialEq, Default)]
#[cfg_attr(feature = "serde", derive(serde::Serialize, serde::Deserialize))]
pub struct AlsTrackDelay {
    /// Signed delay magnitude (`ms` when `!is_sample_based`, samples otherwise).
    pub value: f64,
    /// Whether `value` is specified in samples (`<IsValueSampleBased Value="true"/>`).
    pub is_sample_based: bool,
}

/// One audio or MIDI routing endpoint (`<AudioInputRouting>`, `<AudioOutputRouting>`, etc.).
#[derive(Debug, Clone, Default, PartialEq, Eq)]
#[cfg_attr(feature = "serde", derive(serde::Serialize, serde::Deserialize))]
pub struct AlsRouting {
    /// Raw Ableton routing target string (e.g. `"AudioOut/GroupTrack"`, `"AudioOut/Track.53/TrackIn"`).
    pub target: String,
    /// Upper display label shown in Live's I/O chooser.
    pub upper_display: String,
    /// Lower display label shown in Live's I/O chooser.
    pub lower_display: String,
}

/// One track send level slot (`<Sends><TrackSendHolder>`).
#[derive(Debug, Clone, PartialEq)]
#[cfg_attr(feature = "serde", derive(serde::Serialize, serde::Deserialize))]
pub struct AlsSend {
    /// Zero-based send index matching return track order.
    pub index: usize,
    /// Linear send amplitude (`0.0003162277571` ~= `-70 dB` silent floor, `1.0` = `0 dB`).
    pub level: f64,
    /// Whether this send is pre-fader (populated from `<LiveSet><SendsPre>`).
    pub pre_fader: bool,
}

/// One comping take lane (`<TakeLanes><TakeLanes><TakeLane>`).
#[derive(Debug, Clone, Default, PartialEq)]
#[cfg_attr(feature = "serde", derive(serde::Serialize, serde::Deserialize))]
pub struct AlsTakeLane {
    /// Take lane XML `Id`.
    pub id: i64,
    /// Take lane display name.
    pub name: String,
    /// Audio clips stored inside this take lane.
    pub audio_clips: Vec<AlsAudioClip>,
    /// MIDI clips stored inside this take lane.
    pub midi_clips: Vec<AlsMidiClip>,
}

/// A track (Audio, MIDI, Group, Return, or Master/Main) in an Ableton Live Set.
#[derive(Debug, Clone, PartialEq)]
#[cfg_attr(feature = "serde", derive(serde::Serialize, serde::Deserialize))]
pub struct AlsTrack {
    /// Track XML `Id` (`-1` for Master/Main when absent).
    pub id: i64,
    /// Track kind.
    pub kind: AlsTrackKind,
    /// Effective display name (`EffectiveName`, falling back to `UserName`).
    pub name: String,
    /// Explicit user-assigned name (`UserName`), if any.
    pub user_name: String,
    /// Normalized colour palette index (`0..70`), decoded from Live 10 `ColorIndex` or Live 11+ `Color`.
    pub color_index: Option<u8>,
    /// Parent group track `Id` (`None` when `<TrackGroupId Value="-1"/>`).
    pub track_group_id: Option<i64>,
    /// Whether a group track is unfolded (`<TrackUnfolded>`).
    pub unfolded: bool,
    /// Whether the track is currently frozen (`<Freeze>`).
    pub frozen: bool,
    /// Audio clips captured inside `<FreezeSequencer>` (usable as frozen-audio fallback).
    pub freeze_clips: Vec<AlsAudioClip>,
    /// Linear volume amplitude (`0.0..=2.0`, `1.0` = `0 dB`).
    pub volume: f64,
    /// Stereo balance pan (`-1.0..=1.0`).
    pub pan: f64,
    /// Pan mode (`StereoBalance` vs `SplitStereo`).
    pub pan_mode: AlsPanMode,
    /// Split-stereo left channel pan (`-1.0..=1.0`).
    pub split_pan_l: f64,
    /// Split-stereo right channel pan (`-1.0..=1.0`).
    pub split_pan_r: f64,
    /// Track speaker active state (`true` = audible, `false` = muted!).
    pub speaker: bool,
    /// Track solo state (`<SoloSink>`).
    pub solo: bool,
    /// Track delay setting (`<TrackDelay>`).
    pub track_delay: AlsTrackDelay,
    /// Track delay convenience value in milliseconds (`0.0` if sample-based).
    pub track_delay_ms: f64,
    /// Input monitoring mode (`<MonitoringEnum>`).
    pub monitoring_enum: AlsMonitoringMode,
    /// Audio input routing (`<AudioInputRouting>`).
    pub audio_in: Option<AlsRouting>,
    /// Audio output routing (`<AudioOutputRouting>`).
    pub audio_out: Option<AlsRouting>,
    /// MIDI input routing (`<MidiInputRouting>`).
    pub midi_in: Option<AlsRouting>,
    /// MIDI output routing (`<MidiOutputRouting>`).
    pub midi_out: Option<AlsRouting>,
    /// Track send slots (`<Mixer><Sends><TrackSendHolder>`).
    pub sends: Vec<AlsSend>,
    /// Arrangement audio clips (`<MainSequencer><Sample><ArrangerAutomation><Events>`).
    pub audio_clips: Vec<AlsAudioClip>,
    /// Arrangement MIDI clips (`<MainSequencer><ClipTimeable><ArrangerAutomation><Events>`).
    pub midi_clips: Vec<AlsMidiClip>,
    /// Comping take lanes (`<TakeLanes><TakeLanes><TakeLane>`).
    pub take_lanes: Vec<AlsTakeLane>,
    /// Whether comping take lanes are folded in Live (`<AreTakeLanesFolded>`).
    pub take_lanes_folded: bool,
    /// Track automation envelopes (`<AutomationEnvelopes><Envelopes><AutomationEnvelope>`).
    pub automation_envelopes: Vec<AlsAutomationEnvelope>,
    /// Ordered device chain (`<DeviceChain><DeviceChain><Devices>`).
    pub device_chain: Vec<AlsDevice>,
}

impl AlsTrack {
    /// Creates a track with Ableton's default mixer values.
    pub fn new(id: i64, kind: AlsTrackKind) -> Self {
        Self {
            id,
            kind,
            name: String::new(),
            user_name: String::new(),
            color_index: None,
            track_group_id: None,
            unfolded: true,
            frozen: false,
            freeze_clips: Vec::new(),
            volume: 1.0,
            pan: 0.0,
            pan_mode: AlsPanMode::StereoBalance,
            split_pan_l: -1.0,
            split_pan_r: 1.0,
            speaker: true,
            solo: false,
            track_delay: AlsTrackDelay::default(),
            track_delay_ms: 0.0,
            monitoring_enum: AlsMonitoringMode::Auto,
            audio_in: None,
            audio_out: None,
            midi_in: None,
            midi_out: None,
            sends: Vec::new(),
            audio_clips: Vec::new(),
            midi_clips: Vec::new(),
            take_lanes: Vec::new(),
            take_lanes_folded: true,
            automation_envelopes: Vec::new(),
            device_chain: Vec::new(),
        }
    }

    /// Creates a default empty Master/Main track.
    pub fn new_master() -> Self {
        let mut track = Self::new(-1, AlsTrackKind::Master);
        track.name = "Master".to_string();
        track
    }
}
