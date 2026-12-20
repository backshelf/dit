//! Typed intermediate representation (`AlsSet`) for Ableton Live Set (`.als`) files.
//!
//! Owns the pure data model emitted by the streaming parser in [`crate::parser`]. Deliberately
//! carries zero `dit-core`, `trace-core`, or filesystem dependencies.

pub mod automation;
pub mod clips;
pub mod devices;
pub mod tracks;

use std::collections::HashMap;

pub use automation::{
    AlsAutomationEnvelope, AlsAutomationEvent, AlsBezierControl, AlsBoolEvent, AlsEnumEvent,
    AlsFloatEvent,
};
pub use clips::{
    AlsAudioClip, AlsBeatsWarpParams, AlsClipFades, AlsClipKind, AlsClipLoop, AlsComplexProParams,
    AlsMidiClip, AlsMidiNote, AlsPerNoteEvent, AlsPerNoteEventList, AlsTextureWarpParams,
    AlsTonesWarpParams, AlsWarpMarker, AlsWarpMode,
};
pub use devices::{
    AlsDevice, AlsDrumPadInfo, AlsMacroMapping, AlsMacroVariation, AlsParamValue, AlsPluginParam,
    AlsRackChain, AlsRackChainMixer, AlsRackKind, AlsRackMacro, AlsSidechain, AlsZoneRange,
};
pub use tracks::{
    AlsMonitoringMode, AlsPanMode, AlsRouting, AlsSend, AlsTakeLane, AlsTrack, AlsTrackDelay,
    AlsTrackKind,
};

/// Top-level typed representation of a parsed Ableton Live Set (`.als`).
#[derive(Debug, Clone, PartialEq)]
#[cfg_attr(feature = "serde", derive(serde::Serialize, serde::Deserialize))]
pub struct AlsSet {
    /// `<Ableton Creator="...">` attribute (e.g. `"Ableton Live 12.3"`).
    pub creator: String,
    /// `<Ableton MajorVersion="...">` schema major integer (typically `5`).
    pub major_version: u32,
    /// `<Ableton MinorVersion="...">` attribute (e.g. `"12.0_12300"`).
    pub minor_version: String,
    /// Parsed Ableton Live product major version (e.g. `10`, `11`, `12`, `13`).
    pub live_major: Option<u32>,
    /// Global scale selection (`<LiveSet><ScaleInformation>`), if present.
    pub global_scale: Option<AlsScaleInfo>,
    /// Whether global scale snap (`<LiveSet><InKey>`) is enabled.
    pub in_key: bool,
    /// Manual tempo BPM from the Master/Main track mixer.
    pub tempo_manual: f64,
    /// Manual time signature from the Master/Main track mixer, if present.
    pub time_signature_manual: Option<AlsTimeSignature>,
    /// Resolved tempo automation events from Master/Main track envelopes.
    pub tempo_envelope: Vec<AlsFloatEvent>,
    /// Resolved time signature automation events from Master/Main track envelopes.
    pub time_sig_envelope: Vec<AlsEnumEvent>,
    /// Arrangement cue points / locators sorted by beat time.
    pub locators: Vec<AlsLocator>,
    /// Global arrangement transport loop region.
    pub arrangement_loop: AlsLoopRegion,
    /// Global groove amount percentage (`0.0..=131.25`, default `100.0`).
    pub global_groove_amount: f64,
    /// Grooves defined in `<LiveSet><GroovePool>`.
    pub groove_pool: Vec<AlsGroove>,
    /// Pre-fader send flags (`<LiveSet><SendsPre><SendPreBool>`), indexed by return track order.
    pub sends_pre: Vec<bool>,
    /// Mixable tracks in document order (`Audio`, `Midi`, `Group`, `Return`).
    pub tracks: Vec<AlsTrack>,
    /// Master/Main track (`<MasterTrack>` in Live 10–11, `<MainTrack>` in Live 12–13).
    pub master_track: AlsTrack,
    /// Session View clips encountered and recorded for reporting (not placed on arrangement).
    pub dropped_session_clips: Vec<AlsDroppedSessionClip>,
    /// Pass-2 resolved lookup from `PointeeId` to its owning parameter/target.
    pub pointee_table: HashMap<u64, AlsPointeeTarget>,
}

impl Default for AlsSet {
    fn default() -> Self {
        Self {
            creator: String::new(),
            major_version: 0,
            minor_version: String::new(),
            live_major: None,
            global_scale: None,
            in_key: false,
            tempo_manual: 120.0,
            time_signature_manual: None,
            tempo_envelope: Vec::new(),
            time_sig_envelope: Vec::new(),
            locators: Vec::new(),
            arrangement_loop: AlsLoopRegion::default(),
            global_groove_amount: 100.0,
            groove_pool: Vec::new(),
            sends_pre: Vec::new(),
            tracks: Vec::new(),
            master_track: AlsTrack::new_master(),
            dropped_session_clips: Vec::new(),
            pointee_table: HashMap::new(),
        }
    }
}

/// Musical time signature `(numerator, denominator)`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[cfg_attr(feature = "serde", derive(serde::Serialize, serde::Deserialize))]
pub struct AlsTimeSignature {
    /// Beats per bar (numerator, `1..=99`).
    pub numerator: u32,
    /// Beat unit (denominator: `1`, `2`, `4`, `8`, or `16`).
    pub denominator: u32,
}

/// Musical scale root and mode name (`<ScaleInformation>`).
#[derive(Debug, Clone, PartialEq, Eq)]
#[cfg_attr(feature = "serde", derive(serde::Serialize, serde::Deserialize))]
pub struct AlsScaleInfo {
    /// Pitch-class root (`0` = C .. `11` = B).
    pub root: u8,
    /// Human-readable root name (`"C"`, `"C#"`, ...).
    pub root_name: String,
    /// Scale name (e.g. `"Major"`, `"Minor"`), decoded from string or Live 12+ index.
    pub name: String,
    /// Raw Live 12+ numeric scale index when stored as an integer.
    pub name_index: Option<u32>,
}

/// Arrangement cue point / locator (`<Locator>`).
#[derive(Debug, Clone, PartialEq)]
#[cfg_attr(feature = "serde", derive(serde::Serialize, serde::Deserialize))]
pub struct AlsLocator {
    /// Locator XML `Id`.
    pub id: i64,
    /// Timeline position in quarter-note beats.
    pub time: f64,
    /// Display name.
    pub name: String,
    /// Optional user annotation.
    pub annotation: String,
}

/// Global arrangement loop region (`<Transport>`).
#[derive(Debug, Clone, PartialEq)]
#[cfg_attr(feature = "serde", derive(serde::Serialize, serde::Deserialize))]
pub struct AlsLoopRegion {
    /// Whether arrangement looping is active.
    pub on: bool,
    /// Loop start in quarter-note beats.
    pub start: f64,
    /// Loop length in quarter-note beats.
    pub length: f64,
}

impl Default for AlsLoopRegion {
    fn default() -> Self {
        Self {
            on: false,
            start: 0.0,
            length: 16.0,
        }
    }
}

/// One groove entry in `<GroovePool>`.
#[derive(Debug, Clone, PartialEq)]
#[cfg_attr(feature = "serde", derive(serde::Serialize, serde::Deserialize))]
pub struct AlsGroove {
    /// Groove `Id` referenced by `GrooveSettings/GrooveId` on clips.
    pub id: i64,
    /// Groove display name (e.g. `"Swing 16ths 59"`).
    pub name: String,
    /// Grid subdivision enum (`0` = 1/4, `1` = 1/8, `2` = 1/8T, `3` = 1/16, ...).
    pub grid: i32,
    /// Quantization amount (`0.0..=100.0`).
    pub quantization_amount: f64,
    /// Timing swing amount (`0.0..=100.0`).
    pub timing_amount: f64,
    /// Random timing amount (`0.0..=100.0`).
    pub random_amount: f64,
    /// Velocity amount (`-100.0..=100.0`).
    pub velocity_amount: f64,
    /// Embedded groove pattern MIDI clip, when present.
    pub clip: Option<AlsMidiClip>,
}

/// Summary of a Session View clip encountered during parsing (not imported to arrangement).
#[derive(Debug, Clone, PartialEq, Eq)]
#[cfg_attr(feature = "serde", derive(serde::Serialize, serde::Deserialize))]
pub struct AlsDroppedSessionClip {
    /// Owning track XML `Id`.
    pub track_id: i64,
    /// Owning track display name.
    pub track_name: String,
    /// Session clip slot index.
    pub slot_index: usize,
    /// Whether the clip was an audio or MIDI clip.
    pub kind: AlsClipKind,
    /// Clip name, if non-empty.
    pub clip_name: String,
}

/// Classification of an Ableton `<FileRef>` relative path type.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[cfg_attr(feature = "serde", derive(serde::Serialize, serde::Deserialize))]
pub enum AlsSampleKind {
    /// Inside the Ableton project folder (`RelativePathType == 3`).
    Project,
    /// Inside an Ableton Core/User/Pack library (`RelativePathType == 5 | 6 | 7`).
    Library,
    /// Outside project and library (`RelativePathType == 1` or other).
    Outside,
}

/// File reference parsed from a `<FileRef>` element across Live 10–13 schemas.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
#[cfg_attr(feature = "serde", derive(serde::Serialize, serde::Deserialize))]
pub struct AlsFileRef {
    /// Absolute path stored in `<Path Value="..."/>`.
    pub path: Option<String>,
    /// Project- or library-relative path (`<RelativePath Value="..."/>` or joined Live 10 elements).
    pub relative_path: Option<String>,
    /// Bare file name (`<Name Value="..."/>`), primarily Live 10.
    pub name: Option<String>,
    /// Raw `RelativePathType` code (`1`, `3`, `5`, `6`, `7`, ...).
    pub relative_path_type: Option<i32>,
    /// Whether `<HasRelativePath Value="true"/>` was set.
    pub has_relative_path: bool,
    /// Ableton Pack name (`<LivePackName Value="..."/>`), e.g. `"Core Library"`.
    pub live_pack_name: Option<String>,
    /// Ableton Pack identifier (`<LivePackId Value="..."/>`).
    pub live_pack_id: Option<String>,
    /// Original audio file size in bytes (`<OriginalFileSize>`).
    pub original_file_size: Option<u64>,
    /// Original file CRC (`<OriginalCrc>`).
    pub original_crc: Option<u64>,
    /// File type integer (`<Type Value="..."/>`).
    pub file_type: Option<i32>,
}

impl AlsFileRef {
    /// Classifies the reference using Ableton's `RelativePathType`.
    pub fn kind(&self) -> AlsSampleKind {
        match self.relative_path_type {
            Some(3) => AlsSampleKind::Project,
            Some(5..=7) => AlsSampleKind::Library,
            _ => AlsSampleKind::Outside,
        }
    }

    /// Returns the best canonical display path (`path`, else `relative_path`, else `name`).
    pub fn primary_path(&self) -> Option<&str> {
        self.path
            .as_deref()
            .filter(|s| !s.is_empty())
            .or_else(|| self.relative_path.as_deref().filter(|s| !s.is_empty()))
            .or_else(|| self.name.as_deref().filter(|s| !s.is_empty()))
    }

    /// Returns `true` if no path, relative path, or name was populated.
    pub fn is_empty(&self) -> bool {
        self.primary_path().is_none()
    }
}

/// One step in a path addressing a device inside a track or nested rack tree.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
#[cfg_attr(feature = "serde", derive(serde::Serialize, serde::Deserialize))]
pub enum AlsDevicePathSegment {
    /// Index into the current device chain (`Devices/*`).
    Device(usize),
    /// Index into a rack's normal `Branches/*`.
    Chain(usize),
    /// Index into a rack's `ReturnBranches/*`.
    ReturnChain(usize),
}

/// Standard mixer parameter targeted by automation or modulation.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
#[cfg_attr(feature = "serde", derive(serde::Serialize, serde::Deserialize))]
pub enum AlsMixerParam {
    /// Track or chain volume fader.
    Volume,
    /// Stereo balance pan (`Pan` or `Panorama`).
    Pan,
    /// Split-stereo left pan.
    SplitPanL,
    /// Split-stereo right pan.
    SplitPanR,
    /// Track or chain active speaker (inverted mute).
    Speaker,
    /// Crossfader assignment (`A`/`Off`/`B`).
    CrossFadeState,
    /// Any other mixer parameter by XML tag name.
    Other(String),
}

/// Semantic target identified by a `PointeeId`.
#[derive(Debug, Clone, PartialEq, Eq)]
#[cfg_attr(feature = "serde", derive(serde::Serialize, serde::Deserialize))]
pub enum AlsPointeeKind {
    /// Global song tempo (`MasterTrack/MainTrack -> Mixer -> Tempo`).
    Tempo,
    /// Global song time signature (`MasterTrack/MainTrack -> Mixer -> TimeSignature`).
    TimeSignature,
    /// Global groove amount (`MasterTrack/MainTrack -> Mixer -> GlobalGrooveAmount`).
    GlobalGrooveAmount,
    /// Track mixer control (Volume, Pan, Speaker, etc.).
    TrackMixer {
        /// Which mixer parameter is targeted.
        param: AlsMixerParam,
    },
    /// Track send level (`Sends/TrackSendHolder[send_index]/Send`).
    TrackSend {
        /// Zero-based index matching return track order.
        send_index: usize,
    },
    /// Device on/off bypass switch (`<On>`).
    DeviceBypass {
        /// Path from the owning track's device chain to the device.
        device_path: Vec<AlsDevicePathSegment>,
    },
    /// Built-in Ableton device parameter.
    NativeDeviceParam {
        /// Path from the owning track's device chain to the device.
        device_path: Vec<AlsDevicePathSegment>,
        /// XML element tag of the owning native device (e.g. `"AutoFilter2"`).
        device_tag: String,
        /// Slash-separated parameter element path within the device (e.g. `"Filter_Frequency"`).
        param_path: String,
    },
    /// Hosted third-party AU / VST3 / VST2 plugin parameter.
    PluginParam {
        /// Path from the owning track's device chain to the plugin device.
        device_path: Vec<AlsDevicePathSegment>,
        /// Plugin display name, if parsed.
        plugin_name: String,
        /// Native plugin `ParameterId` (VST3 `ParamID` or AU `AudioUnitParameterID`).
        parameter_id: i32,
        /// Human-readable `ParameterName`.
        parameter_name: String,
    },
    /// Rack macro control knob (`MacroControls.N`).
    RackMacro {
        /// Path to the owning rack device.
        device_path: Vec<AlsDevicePathSegment>,
        /// Zero-based macro index (`0..16` in Live 12, `0..64` in Live 13).
        macro_index: usize,
    },
    /// Rack chain selector (`ChainSelector`).
    RackChainSelector {
        /// Path to the owning rack device.
        device_path: Vec<AlsDevicePathSegment>,
    },
    /// Rack branch mixer control (`Branch -> MixerDevice -> Volume/Panorama/Speaker`).
    RackChainMixer {
        /// Path ending in [`AlsDevicePathSegment::Chain`] or [`AlsDevicePathSegment::ReturnChain`].
        device_path: Vec<AlsDevicePathSegment>,
        /// Which branch mixer control is targeted.
        param: AlsMixerParam,
    },
    /// Rack branch send level (`DrumBranch -> MixerDevice -> SendInfos`).
    RackChainSend {
        /// Path ending in [`AlsDevicePathSegment::Chain`].
        device_path: Vec<AlsDevicePathSegment>,
        /// Zero-based index into the rack's return chains.
        send_index: usize,
    },
    /// Clip MIDI controller envelope (`MainSequencer/MidiControllers/ControllerTargets.N`).
    ClipMidiController {
        /// Ableton controller index (`0..127` CC, `128` pitch bend, `129` aftertouch, etc.).
        controller: u32,
    },
    /// Audio clip modulation target (`TranspositionModulationTarget`, `VolumeModulationTarget`, etc.).
    ClipModulation {
        /// Element name of the modulation target.
        target: String,
    },
    /// Max for Live device parameter (`MxDevice*`).
    M4lParam {
        /// Path to the owning M4L device.
        device_path: Vec<AlsDevicePathSegment>,
        /// XML tag (`MxDeviceAudioEffect`, `MxDeviceInstrument`, `MxDeviceMidiEffect`).
        device_tag: String,
        /// Parameter name or element path.
        param_name: String,
    },
    /// Fallback target when a pointee sits in an unmapped subtree.
    Other {
        /// Slash-separated XML path relative to the owning track or `LiveSet`.
        path: String,
    },
}

/// Entry in [`AlsSet::pointee_table`] resolving a `PointeeId` to its owning track and parameter.
#[derive(Debug, Clone, PartialEq, Eq)]
#[cfg_attr(feature = "serde", derive(serde::Serialize, serde::Deserialize))]
pub struct AlsPointeeTarget {
    /// Owning track XML `Id` (`None` for master/global targets without an `Id`).
    pub track_id: Option<i64>,
    /// `true` when the target belongs to `<MasterTrack>` / `<MainTrack>`.
    pub is_master: bool,
    /// `true` when recorded from a `<ModulationTarget>` rather than `<AutomationTarget>`.
    pub is_modulation: bool,
    /// Semantic target description.
    pub kind: AlsPointeeKind,
}
